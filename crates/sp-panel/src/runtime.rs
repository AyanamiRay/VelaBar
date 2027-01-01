//! Main X11 panel runtime: dock window lifecycle, event loop, Unix IPC server,
//! live hot-reload, RandR hotplug, XEmbed tray, and clean shutdown.

#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(unix)]
use anyhow::Context;
use anyhow::Result;
use chrono::Local;
use sp_core::desktop_entry::{self, DesktopApp};
#[cfg(unix)]
use sp_core::ipc::{IpcRequest, IpcResponse, PanelStatus};
use sp_core::paths::AppPaths;
use sp_core::settings::{PanelConfig, Resolver};
use sp_core::single_instance::{self, LockOutcome};
use sp_core::telemetry::{self, TelemetrySampler};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as RandrExt};
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt, CreateWindowAux, EventMask, WindowClass,
};
use x11rb::protocol::Event;

use crate::atoms::Atoms;
use crate::ewmh::{self, DesktopState, MonitorGeometry};
use crate::layout::{self, BarLayout, HitTarget, LayoutInput};
use crate::popup::{self, ActivePopup, PopupAction};
use crate::render::{self, PopupView, Renderer};
use crate::theme::Theme;
use crate::tray::SystemTray;
use crate::x11_env;

/// Runtime options passed from `sp-cli`.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Wait up to this duration for the X11 display server at boot/login.
    pub wait_display: Duration,
    /// Optional PNG path to dump the rendered taskbar frame (for visual verification).
    pub dump_png: Option<PathBuf>,
    /// Optional auto-exit timer in milliseconds (for headless CI/Xvfb tests).
    pub exit_after_ms: Option<u64>,
}

/// Run the taskbar panel in the current process until asked to quit (`SIGTERM`,
/// IPC `Shutdown`, Power menu Quit, or X11 display teardown).
pub fn run_panel(paths: &AppPaths, opts: RunOptions) -> Result<()> {
    paths.ensure_dirs()?;

    // 1. Kernel advisory single-instance lock — eliminates duplicate overlapping panels!
    let _lock = match single_instance::try_acquire(&paths.panel_lock_file())? {
        LockOutcome::Acquired(l) => l,
        LockOutcome::AlreadyRunning { existing_pid } => {
            tracing::info!(?existing_pid, "smooth-panel is already running; exiting cleanly");
            return Ok(());
        }
    };

    // 2. Load configuration
    let mut config = Resolver::from_process()?.to_panel_config();
    let mut theme = Theme::by_name(&config.theme);

    // 3. Connect to X11 (patiently waiting during login race when `--wait-display` is active)
    let (conn, screen_num, display_name) = x11_env::connect_with_wait(opts.wait_display)?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let depth = screen.root_depth;
    let visual = screen.root_visual;

    let atoms = Atoms::intern(&conn, screen_num)?;

    // Subscribe to root EWMH + RandR hotplug events
    conn.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new()
            .event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
    )?;
    let _ = conn.randr_select_input(
        root,
        randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::OUTPUT_CHANGE,
    );

    let monitors = ewmh::discover_monitors(
        &conn,
        root,
        screen.width_in_pixels,
        screen.height_in_pixels,
    );
    let mut monitor: MonitorGeometry = ewmh::pick_monitor(&monitors, &config.monitor);

    // 4. Create the borderless EWMH dock window
    let panel_win = conn.generate_id()?;
    let bar_mask = EventMask::EXPOSURE
        | EventMask::BUTTON_PRESS
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::SUBSTRUCTURE_NOTIFY;

    conn.create_window(
        depth,
        panel_win,
        root,
        monitor.x as i16,
        monitor.y as i16,
        monitor.width,
        config.height,
        0,
        WindowClass::INPUT_OUTPUT,
        visual,
        &CreateWindowAux::new().event_mask(bar_mask),
    )?;

    let gc = conn.generate_id()?;
    conn.create_gc(gc, panel_win, &Default::default())?;

    ewmh::configure_dock_window(&conn, panel_win, &atoms, &monitor, config.position, config.height)?;
    conn.map_window(panel_win)?;
    conn.flush()?;

    // 5. Claim XEmbed system tray (gracefully skipped if another tray already owns it)
    let mut tray = SystemTray::new(config.show_tray);
    let _ = tray.acquire(&conn, root, visual, &atoms);

    // 6. Bind local Unix domain IPC socket (safe to unlink stale file now that we hold flock)
    #[cfg(unix)]
    let ipc_listener = bind_ipc_socket(&paths.socket_path())?;

    // 7. Install graceful termination flag (SIGTERM / SIGINT / SIGHUP)
    let shutdown = Arc::new(AtomicBool::new(false));
    {
        let flag = Arc::clone(&shutdown);
        let _ = ctrlc::set_handler(move || {
            flag.store(true, Ordering::SeqCst);
        });
    }

    // 8. Initial data discovery
    let started_at = Instant::now();
    let mut all_apps = desktop_entry::discover_apps();
    let mut pinned_apps = resolve_pinned_list(&all_apps, &config);
    let mut desktop = DesktopState::new();
    desktop.refresh_all(&conn, root, panel_win, &atoms, config.show_window_icons);

    let mut sampler = TelemetrySampler::new();
    let mut telemetry = sampler.sample(config.show_volume);
    let mut renderer = Renderer::new();
    let mut hovered: Option<HitTarget> = None;
    let mut active_popup: Option<ActivePopup> = None;

    let mut clock_text = format_clock(&config);
    let mut bar_layout = build_layout(
        &monitor,
        &config,
        &desktop,
        pinned_apps.len(),
        tray.icon_count(),
        &telemetry,
        &clock_text,
    );

    // Initial paint
    let initial_pixmap = renderer.render_bar(
        &bar_layout,
        &config,
        &theme,
        &desktop,
        &pinned_apps,
        &telemetry,
        &clock_text,
        hovered,
        false,
    );
    render::blit_to_x11(&conn, panel_win, gc, depth, &initial_pixmap)?;
    tray.position_icons(&conn, bar_layout.tray_area);

    if let Some(png_path) = &opts.dump_png {
        render::save_pixmap_png(&initial_pixmap, png_path)?;
        tracing::info!(path = %png_path.display(), "dumped panel frame PNG");
    }

    tracing::info!(
        display = %display_name,
        monitor = %monitor.name,
        width = monitor.width,
        height = config.height,
        position = %config.position,
        theme = theme.name,
        "smooth-panel ready"
    );

    let mut last_tick = Instant::now();
    let mut last_app_refresh = Instant::now();
    let mut dirty = false;
    let mut popup_dirty = false;

    // 9. Event-driven main loop (0% idle CPU, 16ms responsive input & IPC polling)
    while !shutdown.load(Ordering::SeqCst) {
        if let Some(limit_ms) = opts.exit_after_ms {
            if started_at.elapsed() >= Duration::from_millis(limit_ms) {
                break;
            }
        }

        // Drain all pending X11 events
        loop {
            match conn.poll_for_event() {
                Ok(Some(ev)) => {
                    handle_x11_event(
                        ev,
                        &conn,
                        root,
                        depth,
                        panel_win,
                        &atoms,
                        &mut config,
                        &mut theme,
                        &mut monitor,
                        &mut desktop,
                        &mut tray,
                        &all_apps,
                        &pinned_apps,
                        &mut telemetry,
                        &mut bar_layout,
                        &mut hovered,
                        &mut active_popup,
                        &mut dirty,
                        &mut popup_dirty,
                        &shutdown,
                    );
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "X11 connection closed");
                    shutdown.store(true, Ordering::SeqCst);
                    break;
                }
            }
        }

        // Handle pending Unix IPC commands
        #[cfg(unix)]
        {
            while let Ok((stream, _)) = ipc_listener.accept() {
                let mut ctx = IpcContext {
                    conn: &conn,
                    root,
                    depth,
                    panel_win,
                    atoms: &atoms,
                    display_name: &display_name,
                    started_at,
                    config: &mut config,
                    theme: &mut theme,
                    monitor: &mut monitor,
                    desktop: &mut desktop,
                    tray: &tray,
                    all_apps: &mut all_apps,
                    pinned_apps: &mut pinned_apps,
                    telemetry: &telemetry,
                    bar_layout: &bar_layout,
                    active_popup: &mut active_popup,
                    dirty: &mut dirty,
                    popup_dirty: &mut popup_dirty,
                    shutdown: &shutdown,
                };
                handle_ipc_client(stream, &mut ctx);
            }
        }

        // Periodic 1-second clock & telemetry tick
        if last_tick.elapsed() >= Duration::from_secs(1) {
            last_tick = Instant::now();
            clock_text = format_clock(&config);
            telemetry = sampler.sample(config.show_volume);
            dirty = true;
            if active_popup.as_ref().is_some_and(|p| matches!(p.view, PopupView::Calendar)) {
                popup_dirty = true;
            }
        }

        // Refresh `.desktop` app catalog every 60s so newly `apt install`ed apps appear automatically
        if last_app_refresh.elapsed() >= Duration::from_secs(60) {
            last_app_refresh = Instant::now();
            all_apps = desktop_entry::discover_apps();
            pinned_apps = resolve_pinned_list(&all_apps, &config);
        }

        if dirty {
            bar_layout = build_layout(
                &monitor,
                &config,
                &desktop,
                pinned_apps.len(),
                tray.icon_count(),
                &telemetry,
                &clock_text,
            );
            let pixmap = renderer.render_bar(
                &bar_layout,
                &config,
                &theme,
                &desktop,
                &pinned_apps,
                &telemetry,
                &clock_text,
                hovered,
                active_popup
                    .as_ref()
                    .is_some_and(|p| matches!(p.view, PopupView::Launcher { .. })),
            );
            if let Err(e) = render::blit_to_x11(&conn, panel_win, gc, depth, &pixmap) {
                tracing::warn!(error = %e, "X11 blit error");
                break;
            }
            tray.position_icons(&conn, bar_layout.tray_area);
            dirty = false;
        }

        if popup_dirty {
            if let Some(pop) = &active_popup {
                let _ = pop.render(
                    &conn,
                    depth,
                    &mut renderer,
                    &all_apps,
                    &telemetry,
                    &theme,
                    config.font_size,
                );
            }
            popup_dirty = false;
        }

        std::thread::sleep(Duration::from_millis(16));
    }

    // 10. Clean teardown — NEVER leave tray apps dead or stale sockets behind!
    if let Some(pop) = active_popup.take() {
        pop.close(&conn);
    }
    tray.release_all(&conn, root);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(panel_win);
    let _ = conn.flush();
    let _ = std::fs::remove_file(paths.socket_path());

    tracing::info!("smooth-panel exited cleanly");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_x11_event<C: Connection>(
    ev: Event,
    conn: &C,
    root: u32,
    depth: u8,
    panel_win: u32,
    atoms: &Atoms,
    config: &mut PanelConfig,
    theme: &mut Theme,
    monitor: &mut MonitorGeometry,
    desktop: &mut DesktopState,
    tray: &mut SystemTray,
    all_apps: &[DesktopApp],
    pinned_apps: &[DesktopApp],
    telemetry: &mut telemetry::TelemetrySnapshot,
    bar_layout: &mut BarLayout,
    hovered: &mut Option<HitTarget>,
    active_popup: &mut Option<ActivePopup>,
    dirty: &mut bool,
    popup_dirty: &mut bool,
    shutdown: &Arc<AtomicBool>,
) {
    match ev {
        Event::Expose(e) => {
            if e.window == panel_win {
                *dirty = true;
            } else if active_popup.as_ref().is_some_and(|p| p.window == e.window) {
                *popup_dirty = true;
            }
        }
        Event::PropertyNotify(e) => {
            if e.window == root {
                if e.atom == atoms.net_client_list {
                    desktop.refresh_clients(conn, root, panel_win, atoms, config.show_window_icons);
                    *dirty = true;
                } else if e.atom == atoms.net_active_window {
                    desktop.refresh_active_window(conn, root, atoms);
                    *dirty = true;
                } else if e.atom == atoms.net_current_desktop
                    || e.atom == atoms.net_number_of_desktops
                    || e.atom == atoms.net_desktop_names
                {
                    desktop.refresh_workspaces(conn, root, atoms);
                    *dirty = true;
                }
            } else if desktop.refresh_single_window(
                conn,
                e.window,
                atoms,
                e.atom,
                config.show_window_icons,
            ) {
                *dirty = true;
            }
        }
        Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
            let screen = &conn.setup().roots[0];
            let monitors = ewmh::discover_monitors(
                conn,
                root,
                screen.width_in_pixels,
                screen.height_in_pixels,
            );
            let next = ewmh::pick_monitor(&monitors, &config.monitor);
            if next != *monitor {
                *monitor = next;
                let _ = ewmh::configure_dock_window(
                    conn,
                    panel_win,
                    atoms,
                    monitor,
                    config.position,
                    config.height,
                );
                let _ = conn.flush();
                *dirty = true;
            }
        }
        Event::ClientMessage(cm) if tray.handle_client_message(conn, panel_win, atoms, &cm) => {
            *dirty = true;
        }
        Event::DestroyNotify(e) if tray.handle_window_removed(e.window) => {
            *dirty = true;
        }
        Event::ReparentNotify(e)
            if e.parent != panel_win && tray.handle_window_removed(e.window) =>
        {
            *dirty = true;
        }
        Event::MotionNotify(e) => {
            if e.event == panel_win {
                let hit = bar_layout.hit_test(i32::from(e.event_x), i32::from(e.event_y));
                if hit != *hovered {
                    *hovered = hit;
                    *dirty = true;
                }
            } else if let Some(pop) = active_popup.as_mut() {
                if pop.window == e.event && pop.on_motion(i32::from(e.event_x), i32::from(e.event_y))
                {
                    *popup_dirty = true;
                }
            }
        }
        Event::LeaveNotify(e) if e.event == panel_win && hovered.is_some() => {
            *hovered = None;
            *dirty = true;
        }
        Event::KeyPress(e) => {
            if let Some(pop) = active_popup.as_mut() {
                let shift = (u16::from(e.state) & 1) != 0;
                let (changed, action) = pop.on_key(e.detail, shift, all_apps);
                if changed {
                    *popup_dirty = true;
                }
                if !matches!(action, PopupAction::None) {
                    apply_popup_action(
                        conn,
                        root,
                        panel_win,
                        atoms,
                        config,
                        theme,
                        monitor,
                        desktop,
                        active_popup,
                        action,
                        dirty,
                        shutdown,
                    );
                }
            }
        }
        Event::ButtonPress(e) => {
            if let Some(pop) = active_popup.as_mut() {
                if pop.window == e.event {
                    let action = pop.on_button(
                        e.detail,
                        i32::from(e.event_x),
                        i32::from(e.event_y),
                        all_apps,
                    );
                    *popup_dirty = true;
                    if !matches!(action, PopupAction::None) {
                        apply_popup_action(
                            conn,
                            root,
                            panel_win,
                            atoms,
                            config,
                            theme,
                            monitor,
                            desktop,
                            active_popup,
                            action,
                            dirty,
                            shutdown,
                        );
                    }
                    return;
                }
            }

            if e.event != panel_win {
                return;
            }

            let hit = bar_layout.hit_test(i32::from(e.event_x), i32::from(e.event_y));
            let Some(target) = hit else {
                if let Some(pop) = active_popup.take() {
                    pop.close(conn);
                    *dirty = true;
                }
                return;
            };

            match (target, e.detail) {
                (HitTarget::Launcher, 1) => {
                    let was_launcher = active_popup
                        .as_ref()
                        .is_some_and(|p| matches!(p.view, PopupView::Launcher { .. }));
                    if let Some(pop) = active_popup.take() {
                        pop.close(conn);
                    }
                    if !was_launcher {
                        if let Ok(pop) = ActivePopup::open(
                            conn,
                            root,
                            depth,
                            atoms,
                            monitor,
                            config.position,
                            config.height,
                            monitor.x + bar_layout.launcher.x,
                            PopupView::Launcher {
                                query: String::new(),
                                selected: 0,
                                scroll: 0,
                                category: None,
                            },
                        ) {
                            *active_popup = Some(pop);
                            *popup_dirty = true;
                        }
                    }
                    *dirty = true;
                }
                (HitTarget::PinnedApp(idx), 1) => {
                    if let Some(pop) = active_popup.take() {
                        pop.close(conn);
                    }
                    if let Some(app) = pinned_apps.get(idx) {
                        let _ = app.launch();
                    }
                }
                (HitTarget::Workspace(idx), 1) => {
                    let _ = ewmh::switch_desktop(conn, root, atoms, idx);
                }
                (HitTarget::Workspace(_), 4) => {
                    let prev = desktop.current_workspace.saturating_sub(1);
                    let _ = ewmh::switch_desktop(conn, root, atoms, prev);
                }
                (HitTarget::Workspace(_), 5) => {
                    let next = (desktop.current_workspace + 1)
                        .min(desktop.workspace_count.saturating_sub(1));
                    let _ = ewmh::switch_desktop(conn, root, atoms, next);
                }
                (HitTarget::Window(wid), 1) => {
                    if let Some(pop) = active_popup.take() {
                        pop.close(conn);
                    }
                    if let Some(win) = desktop.windows.iter().find(|w| w.id == wid) {
                        if win.active && !win.minimized {
                            let _ = ewmh::minimize_window(conn, root, atoms, wid);
                        } else {
                            let _ = ewmh::activate_window(conn, root, atoms, wid);
                        }
                    }
                }
                (HitTarget::Window(wid), 2) => {
                    // Middle click closes window
                    let _ = ewmh::close_window(conn, root, atoms, wid);
                }
                (HitTarget::Window(wid), 3) => {
                    // Right click opens window context menu
                    if let Some(pop) = active_popup.take() {
                        pop.close(conn);
                    }
                    if let Some(win) = desktop.windows.iter().find(|w| w.id == wid) {
                        if let Ok(pop) = ActivePopup::open(
                            conn,
                            root,
                            depth,
                            atoms,
                            monitor,
                            config.position,
                            config.height,
                            monitor.x + i32::from(e.event_x),
                            PopupView::WindowMenu {
                                window_id: wid,
                                title: win.title.clone(),
                                minimized: win.minimized,
                                maximized: win.maximized,
                                workspace_count: desktop.workspace_count,
                                current_desktop: win.desktop,
                                hover_item: None,
                            },
                        ) {
                            *active_popup = Some(pop);
                            *popup_dirty = true;
                        }
                    }
                }
                (HitTarget::Volume, 1) => {
                    telemetry::toggle_mute();
                    telemetry.volume = telemetry::sample_volume();
                    *dirty = true;
                }
                (HitTarget::Volume, 4) => {
                    telemetry::adjust_volume(5);
                    telemetry.volume = telemetry::sample_volume();
                    *dirty = true;
                }
                (HitTarget::Volume, 5) => {
                    telemetry::adjust_volume(-5);
                    telemetry.volume = telemetry::sample_volume();
                    *dirty = true;
                }
                (HitTarget::Clock, 1) => {
                    let was_cal = active_popup
                        .as_ref()
                        .is_some_and(|p| matches!(p.view, PopupView::Calendar));
                    if let Some(pop) = active_popup.take() {
                        pop.close(conn);
                    }
                    if !was_cal {
                        if let Ok(pop) = ActivePopup::open(
                            conn,
                            root,
                            depth,
                            atoms,
                            monitor,
                            config.position,
                            config.height,
                            monitor.x + bar_layout.clock.x - 40,
                            PopupView::Calendar,
                        ) {
                            *active_popup = Some(pop);
                            *popup_dirty = true;
                        }
                    }
                    *dirty = true;
                }
                (HitTarget::Power, 1) => {
                    let was_pwr = active_popup
                        .as_ref()
                        .is_some_and(|p| matches!(p.view, PopupView::PowerMenu { .. }));
                    if let Some(pop) = active_popup.take() {
                        pop.close(conn);
                    }
                    if !was_pwr {
                        let anchor = bar_layout
                            .power
                            .map_or(monitor.x + i32::from(monitor.width) - 220, |r| {
                                monitor.x + r.right() - 220
                            });
                        if let Ok(pop) = ActivePopup::open(
                            conn,
                            root,
                            depth,
                            atoms,
                            monitor,
                            config.position,
                            config.height,
                            anchor,
                            PopupView::PowerMenu { hover_item: None },
                        ) {
                            *active_popup = Some(pop);
                            *popup_dirty = true;
                        }
                    }
                    *dirty = true;
                }
                _ => {}
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_popup_action<C: Connection>(
    conn: &C,
    root: u32,
    panel_win: u32,
    atoms: &Atoms,
    config: &mut PanelConfig,
    theme: &mut Theme,
    monitor: &mut MonitorGeometry,
    desktop: &DesktopState,
    active_popup: &mut Option<ActivePopup>,
    action: PopupAction,
    dirty: &mut bool,
    shutdown: &Arc<AtomicBool>,
) {
    match action {
        PopupAction::None => return,
        PopupAction::Close => {}
        PopupAction::ReloadConfig => {
            if let Ok(resolver) = Resolver::from_process() {
                *config = resolver.to_panel_config();
                *theme = Theme::by_name(&config.theme);
                let screen = &conn.setup().roots[0];
                let monitors = ewmh::discover_monitors(
                    conn,
                    root,
                    screen.width_in_pixels,
                    screen.height_in_pixels,
                );
                *monitor = ewmh::pick_monitor(&monitors, &config.monitor);
                let _ = ewmh::configure_dock_window(
                    conn,
                    panel_win,
                    atoms,
                    monitor,
                    config.position,
                    config.height,
                );
                let _ = conn.flush();
            }
        }
        PopupAction::QuitPanel => {
            shutdown.store(true, Ordering::SeqCst);
        }
        other => {
            popup::execute_window_action(conn, root, atoms, desktop.workspace_count, &other);
        }
    }
    if let Some(pop) = active_popup.take() {
        pop.close(conn);
    }
    *dirty = true;
}

#[cfg(unix)]
struct IpcContext<'a, C: Connection> {
    conn: &'a C,
    root: u32,
    depth: u8,
    panel_win: u32,
    atoms: &'a Atoms,
    display_name: &'a str,
    started_at: Instant,
    config: &'a mut PanelConfig,
    theme: &'a mut Theme,
    monitor: &'a mut MonitorGeometry,
    desktop: &'a mut DesktopState,
    tray: &'a SystemTray,
    all_apps: &'a mut Vec<DesktopApp>,
    pinned_apps: &'a mut Vec<DesktopApp>,
    telemetry: &'a telemetry::TelemetrySnapshot,
    bar_layout: &'a BarLayout,
    active_popup: &'a mut Option<ActivePopup>,
    dirty: &'a mut bool,
    popup_dirty: &'a mut bool,
    shutdown: &'a Arc<AtomicBool>,
}

#[cfg(unix)]
fn handle_ipc_client<C: Connection>(
    mut stream: std::os::unix::net::UnixStream,
    ctx: &mut IpcContext<'_, C>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));

    let mut line = String::new();
    let Ok(n) = BufReader::new(&stream).read_line(&mut line) else {
        return;
    };
    if n == 0 {
        return;
    }

    let response = match serde_json::from_str::<IpcRequest>(line.trim()) {
        Ok(IpcRequest::Ping) => IpcResponse::Pong {
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            uptime_secs: ctx.started_at.elapsed().as_secs(),
        },
        Ok(IpcRequest::Status) => IpcResponse::Status(PanelStatus {
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            uptime_secs: ctx.started_at.elapsed().as_secs(),
            display: ctx.display_name.to_string(),
            monitor: ctx.monitor.name.clone(),
            geometry: format!(
                "{}x{}+{}+{}",
                ctx.monitor.width,
                ctx.config.height,
                ctx.monitor.x,
                ctx.monitor.y
            ),
            position: ctx.config.position.to_string(),
            theme: ctx.theme.name.to_string(),
            window_count: ctx.desktop.windows.len(),
            workspace_count: ctx.desktop.workspace_count as usize,
            active_workspace: ctx.desktop.current_workspace,
            tray_icon_count: ctx.tray.icon_count(),
            cpu_percent: ctx.telemetry.cpu_percent,
            mem_percent: ctx.telemetry.mem_percent,
        }),
        Ok(IpcRequest::Reload) => match Resolver::from_process() {
            Ok(resolver) => {
                *ctx.config = resolver.to_panel_config();
                *ctx.theme = Theme::by_name(&ctx.config.theme);
                *ctx.all_apps = desktop_entry::discover_apps();
                *ctx.pinned_apps = resolve_pinned_list(ctx.all_apps, ctx.config);
                let screen = &ctx.conn.setup().roots[0];
                let monitors = ewmh::discover_monitors(
                    ctx.conn,
                    ctx.root,
                    screen.width_in_pixels,
                    screen.height_in_pixels,
                );
                *ctx.monitor = ewmh::pick_monitor(&monitors, &ctx.config.monitor);
                let _ = ewmh::configure_dock_window(
                    ctx.conn,
                    ctx.panel_win,
                    ctx.atoms,
                    ctx.monitor,
                    ctx.config.position,
                    ctx.config.height,
                );
                let _ = ctx.conn.flush();
                *ctx.dirty = true;
                IpcResponse::Ok {
                    message: "reloaded configuration".to_string(),
                }
            }
            Err(e) => IpcResponse::Error {
                message: format!("reload failed: {e}"),
            },
        },
        Ok(IpcRequest::ToggleLauncher) => {
            if let Some(pop) = ctx.active_popup.take() {
                pop.close(ctx.conn);
            } else if let Ok(pop) = ActivePopup::open(
                ctx.conn,
                ctx.root,
                ctx.depth,
                ctx.atoms,
                ctx.monitor,
                ctx.config.position,
                ctx.config.height,
                ctx.monitor.x + ctx.bar_layout.launcher.x,
                PopupView::Launcher {
                    query: String::new(),
                    selected: 0,
                    scroll: 0,
                    category: None,
                },
            ) {
                *ctx.active_popup = Some(pop);
                *ctx.popup_dirty = true;
            }
            *ctx.dirty = true;
            IpcResponse::Ok {
                message: "toggled launcher".to_string(),
            }
        }
        Ok(IpcRequest::ListWindows) => IpcResponse::Windows {
            windows: ctx.desktop.windows.iter().map(|w| w.to_summary()).collect(),
        },
        Ok(IpcRequest::ListWorkspaces) => IpcResponse::Workspaces {
            workspaces: ctx.desktop.workspace_summaries(),
        },
        Ok(IpcRequest::FocusWindow { id }) => {
            let _ = ewmh::activate_window(ctx.conn, ctx.root, ctx.atoms, id);
            IpcResponse::Ok {
                message: format!("focused 0x{id:x}"),
            }
        }
        Ok(IpcRequest::MinimizeWindow { id }) => {
            let _ = ewmh::minimize_window(ctx.conn, ctx.root, ctx.atoms, id);
            IpcResponse::Ok {
                message: format!("minimized 0x{id:x}"),
            }
        }
        Ok(IpcRequest::CloseWindow { id }) => {
            let _ = ewmh::close_window(ctx.conn, ctx.root, ctx.atoms, id);
            IpcResponse::Ok {
                message: format!("closed 0x{id:x}"),
            }
        }
        Ok(IpcRequest::SwitchWorkspace { index }) => {
            let _ = ewmh::switch_desktop(ctx.conn, ctx.root, ctx.atoms, index);
            IpcResponse::Ok {
                message: format!("switched to workspace {}", index + 1),
            }
        }
        Ok(IpcRequest::Shutdown) => {
            ctx.shutdown.store(true, Ordering::SeqCst);
            IpcResponse::Ok {
                message: "shutting down".to_string(),
            }
        }
        Err(e) => IpcResponse::Error {
            message: format!("invalid IPC request: {e}"),
        },
    };

    if let Ok(mut out) = serde_json::to_string(&response) {
        out.push('\n');
        let _ = stream.write_all(out.as_bytes());
        let _ = stream.flush();
    }
}

#[cfg(unix)]
fn bind_ipc_socket(path: &std::path::Path) -> Result<std::os::unix::net::UnixListener> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    let listener = std::os::unix::net::UnixListener::bind(path)
        .with_context(|| format!("binding IPC socket {}", path.display()))?;
    listener
        .set_nonblocking(true)
        .context("setting IPC socket nonblocking")?;
    Ok(listener)
}

fn format_clock(config: &PanelConfig) -> String {
    Local::now().format(&config.clock_format).to_string()
}

fn resolve_pinned_list(apps: &[DesktopApp], config: &PanelConfig) -> Vec<DesktopApp> {
    config
        .pinned_apps
        .iter()
        .filter_map(|spec| desktop_entry::resolve_pinned(apps, spec))
        .collect()
}

fn build_layout(
    monitor: &MonitorGeometry,
    config: &PanelConfig,
    desktop: &DesktopState,
    pinned_count: usize,
    tray_count: usize,
    telemetry: &telemetry::TelemetrySnapshot,
    clock_text: &str,
) -> BarLayout {
    let visible_ids: Vec<u32> = desktop
        .visible_windows(config.taskbar_all_workspaces)
        .into_iter()
        .map(|w| w.id)
        .collect();
    layout::compute(&LayoutInput {
        width: i32::from(monitor.width),
        height: i32::from(config.height),
        config,
        pinned_count,
        workspace_count: desktop.workspace_count,
        window_ids: &visible_ids,
        tray_count,
        has_battery: telemetry.battery.is_some(),
        has_volume: telemetry.volume.is_some(),
        clock_text_len: clock_text.chars().count(),
    })
}
