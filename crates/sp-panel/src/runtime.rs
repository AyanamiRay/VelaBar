//! Main X11 panel runtime (v0.2.0):
//! - True Linux `poll(2)` event-driven loop (<=1 wakeup/sec idle, <0.5ms input wakeup)
//! - Multi-monitor independent dock bars (`panel.monitor = all`) + RandR hotplug
//! - Compositor-aware 32-bit ARGB transparency & floating pill dock support
//! - 60fps hover fade, popup slide-in, launcher smooth scroll, and gliding Hover Tooltips
//! - Click-outside automatic popup dismissal without risky global X11 grabs
//! - Asynchronous background telemetry, `mtime`-gated app catalog, and D-Bus SNI + XEmbed trays

use std::collections::{HashMap, HashSet};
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
use sp_core::desktop_entry::{self, AppCatalogWorker, DesktopApp};
#[cfg(unix)]
use sp_core::ipc::{IpcRequest, IpcResponse, PanelStatus};
use sp_core::paths::AppPaths;
use sp_core::settings::{self, PanelConfig, PanelPosition, Resolver, SettingsFile, TypedValue};
use sp_core::single_instance::{self, LockOutcome};
use sp_core::telemetry::{NetworkKind, TelemetrySnapshot, TelemetryWorker};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as RandrExt};
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt, CreateWindowAux, EventMask, Gcontext, Window,
    WindowClass,
};
use x11rb::protocol::Event;
#[cfg(unix)]
use x11rb::rust_connection::RustConnection;

use crate::atoms::Atoms;
use crate::ewmh::{self, DesktopState, MonitorGeometry};
use crate::layout::{self, BarLayout, HitTarget, LayoutInput};
use crate::popup::{self, ActivePopup, PopupAction};
use crate::render::{PopupView, Renderer};
use crate::sni::{SniAction, SniHost, SniItem};
use crate::theme::Theme;
use crate::tooltip::{TooltipContent, TooltipController};
use crate::tray::SystemTray;
use crate::visual::WindowVisual;
use crate::x11_env;

const THEMES_CYCLE: &[&str] = &[
    "smooth-dark",
    "nord",
    "catppuccin",
    "debian-slate",
    "smooth-light",
];

/// Runtime options passed from `sp-cli`.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub wait_display: Duration,
    pub dump_png: Option<PathBuf>,
    pub exit_after_ms: Option<u64>,
}

/// One docked taskbar window bound to a physical monitor.
struct PanelSurface {
    window: Window,
    gc: Gcontext,
    monitor: MonitorGeometry,
    layout: BarLayout,
    hovered: Option<HitTarget>,
    hover_alphas: HashMap<HitTarget, f32>,
    dirty: bool,
}

impl PanelSurface {
    #[allow(clippy::too_many_arguments)]
    fn create<C: Connection>(
        conn: &C,
        root: Window,
        visual: &WindowVisual,
        atoms: &Atoms,
        monitor: MonitorGeometry,
        config: &PanelConfig,
        theme: &Theme,
        desktop: &DesktopState,
        pinned_count: usize,
        xembed_tray_count: usize,
        sni_tray_count: usize,
        telemetry: &TelemetrySnapshot,
        clock_text: &str,
    ) -> Result<Self> {
        let (bx, by, bw) = monitor.bar_geometry(config.position, config.height, config.floating);
        let win = conn.generate_id()?;
        let bar_mask = EventMask::EXPOSURE
            | EventMask::BUTTON_PRESS
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::SUBSTRUCTURE_NOTIFY;

        let aux = CreateWindowAux::new()
            .background_pixel(visual.background_pixel(theme.bar_bg))
            .border_pixel(0)
            .colormap(visual.colormap)
            .event_mask(bar_mask);

        conn.create_window(
            visual.depth,
            win,
            root,
            bx as i16,
            by as i16,
            bw,
            config.height,
            0,
            WindowClass::INPUT_OUTPUT,
            visual.visual_id,
            &aux,
        )?;

        let gc = conn.generate_id()?;
        conn.create_gc(gc, win, &Default::default())?;

        ewmh::configure_dock_window(
            conn,
            win,
            atoms,
            &monitor,
            config.position,
            config.height,
            config.floating,
        )?;
        conn.map_window(win)?;

        let layout = build_surface_layout(
            &monitor,
            config,
            desktop,
            pinned_count,
            xembed_tray_count,
            sni_tray_count,
            telemetry,
            clock_text,
        );

        Ok(Self {
            window: win,
            gc,
            monitor,
            layout,
            hovered: None,
            hover_alphas: HashMap::new(),
            dirty: true,
        })
    }

    fn destroy<C: Connection>(self, conn: &C) {
        let _ = conn.free_gc(self.gc);
        let _ = conn.destroy_window(self.window);
    }

    /// Advance 60fps hover fade transitions (~90ms ease-out). Returns `true` if still animating.
    fn tick_hover(&mut self, dt_secs: f32, animations: bool) -> bool {
        let step = if animations {
            (dt_secs / 0.095).clamp(0.05, 1.0)
        } else {
            1.0
        };
        if let Some(h) = self.hovered {
            self.hover_alphas.entry(h).or_insert(0.0);
        }
        let mut changed = false;
        let mut active = false;
        let current = self.hovered;
        self.hover_alphas.retain(|&target, alpha| {
            let goal = if Some(target) == current { 1.0 } else { 0.0 };
            let diff = goal - *alpha;
            if diff.abs() > 0.01 {
                *alpha = (*alpha + diff.signum() * step.min(diff.abs())).clamp(0.0, 1.0);
                changed = true;
                if (*alpha - goal).abs() > 0.01 {
                    active = true;
                }
            } else if (*alpha - goal).abs() > 0.0 {
                *alpha = goal;
                changed = true;
            }
            *alpha > 0.001 || Some(target) == current
        });
        if changed {
            self.dirty = true;
        }
        active
    }

    fn bar_root_rect(&self, config: &PanelConfig) -> (i32, i32, i32, i32) {
        let (bx, by, bw) =
            self.monitor
                .bar_geometry(config.position, config.height, config.floating);
        (bx, by, i32::from(bw), i32::from(config.height))
    }

    fn contains_root_point(&self, config: &PanelConfig, rx: i32, ry: i32) -> bool {
        let (x, y, w, h) = self.bar_root_rect(config);
        rx >= x && rx < x + w && ry >= y && ry < y + h
    }
}

/// Run the taskbar panel until asked to quit (`SIGTERM`, IPC `Shutdown`, Power Quit, or X11 close).
pub fn run_panel(paths: &AppPaths, opts: RunOptions) -> Result<()> {
    paths.ensure_dirs()?;

    // 1. Kernel advisory single-instance lock
    let _lock = match single_instance::try_acquire(&paths.panel_lock_file())? {
        LockOutcome::Acquired(l) => l,
        LockOutcome::AlreadyRunning { existing_pid } => {
            tracing::info!(?existing_pid, "smooth-panel is already running; exiting cleanly");
            return Ok(());
        }
    };

    // 2. Load configuration & theme
    let mut config = Resolver::from_process()?.to_panel_config();
    let mut theme = Theme::by_name(&config.theme);

    // 3. Connect to X11 (patiently waiting during Debian boot login race)
    let (conn, screen_num, display_name) = x11_env::connect_with_wait(opts.wait_display)?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let screen_w = screen.width_in_pixels;
    let screen_h = screen.height_in_pixels;

    let atoms = Atoms::intern(&conn, screen_num)?;
    let visual = WindowVisual::discover(&conn, screen_num, root, &atoms)?;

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

    // 4. Start asynchronous background workers (zero UI main-thread blocking!)
    let telemetry_worker = TelemetryWorker::start(config.show_volume);
    let mut last_tel_gen = telemetry_worker.generation();
    let mut telemetry = telemetry_worker.snapshot();

    let app_worker = AppCatalogWorker::start();
    let mut last_app_gen = app_worker.generation();
    let mut all_apps = app_worker.apps();
    let mut pinned_apps = resolve_pinned_list(&all_apps, &config);

    let sni_host = SniHost::start(config.show_tray);
    let mut last_sni_gen = sni_host.generation();
    let mut sni_items = sni_host.items();

    // 5. Discover monitors and create docked bar surfaces
    let all_monitors = ewmh::discover_monitors(&conn, root, screen_w, screen_h);
    let selected_monitors = ewmh::pick_monitors(&all_monitors, &config.monitor);
    let mut desktop = DesktopState::new();
    let mut clock_text = format_clock(&config);

    let mut surfaces: Vec<PanelSurface> = Vec::with_capacity(selected_monitors.len());
    for (idx, mon) in selected_monitors.into_iter().enumerate() {
        let surf = PanelSurface::create(
            &conn,
            root,
            &visual,
            &atoms,
            mon,
            &config,
            &theme,
            &desktop,
            pinned_apps.len(),
            0,
            if idx == 0 { sni_items.len() } else { 0 },
            &telemetry,
            &clock_text,
        )?;
        surfaces.push(surf);
    }
    conn.flush()?;

    let mut ignored_windows: HashSet<Window> = surfaces.iter().map(|s| s.window).collect();
    desktop.refresh_all(&conn, root, &ignored_windows, &atoms, config.show_window_icons);

    // 6. Claim XEmbed system tray on the primary monitor surface
    let mut tray = SystemTray::new(config.show_tray);
    let _ = tray.acquire(&conn, root, visual.visual_id, &atoms);

    // 7. Bind local Unix domain IPC socket
    #[cfg(unix)]
    let ipc_listener = bind_ipc_socket(&paths.socket_path())?;

    // 8. Install graceful termination flag (SIGTERM / SIGINT / SIGHUP)
    let shutdown = Arc::new(AtomicBool::new(false));
    {
        let flag = Arc::clone(&shutdown);
        let _ = ctrlc::set_handler(move || {
            flag.store(true, Ordering::SeqCst);
        });
    }

    // 9. Renderer, Tooltip controller, and initial paint
    let started_at = Instant::now();
    let mut renderer = Renderer::new();
    let mut tooltip = TooltipController::new();
    let mut active_popup: Option<ActivePopup> = None;
    let mut popup_dirty = false;
    let mut last_pointer_buttons_down = false;

    for (idx, surf) in surfaces.iter_mut().enumerate() {
        let xembed_cnt = if idx == 0 { tray.icon_count() } else { 0 };
        let sni_cnt = if idx == 0 { sni_items.len() } else { 0 };
        let dump_path = if idx == 0 {
            opts.dump_png.as_deref()
        } else {
            None
        };
        surf.layout = build_surface_layout(
            &surf.monitor,
            &config,
            &desktop,
            pinned_apps.len(),
            xembed_cnt,
            sni_cnt,
            &telemetry,
            &clock_text,
        );
        renderer.render_and_blit_bar(
            &conn,
            surf.window,
            surf.gc,
            &visual,
            &surf.layout,
            &config,
            &theme,
            &desktop,
            &pinned_apps,
            if idx == 0 { &sni_items } else { &[] },
            &telemetry,
            &clock_text,
            &surf.hover_alphas,
            false,
            dump_path,
        )?;
        if idx == 0 {
            tray.position_icons(&conn, surf.layout.xembed_tray_area);
        }
        surf.dirty = false;
    }

    if let Some(p) = &opts.dump_png {
        tracing::info!(path = %p.display(), "dumped panel frame PNG");
    }

    tracing::info!(
        display = %display_name,
        monitors = surfaces.len(),
        composited = visual.composited,
        position = %config.position,
        theme = theme.name,
        floating = config.floating,
        "smooth-panel ready"
    );

    let mut last_frame = Instant::now();
    let mut last_clock_check = Instant::now();

    // 10. True event-driven `poll(2)` main loop
    while !shutdown.load(Ordering::SeqCst) {
        if let Some(limit_ms) = opts.exit_after_ms {
            if started_at.elapsed() >= Duration::from_millis(limit_ms) {
                break;
            }
        }

        // Drain all queued X11 events immediately
        loop {
            match conn.poll_for_event() {
                Ok(Some(ev)) => {
                    handle_x11_event(
                        ev,
                        &conn,
                        root,
                        screen_num,
                        &visual,
                        &atoms,
                        &mut config,
                        &mut theme,
                        &mut surfaces,
                        &mut ignored_windows,
                        &mut desktop,
                        &mut tray,
                        &sni_host,
                        &sni_items,
                        &all_apps,
                        &mut pinned_apps,
                        &telemetry_worker,
                        &app_worker,
                        &telemetry,
                        &mut renderer,
                        &mut tooltip,
                        &mut active_popup,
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
                    screen_num,
                    visual: &visual,
                    atoms: &atoms,
                    display_name: &display_name,
                    started_at,
                    config: &mut config,
                    theme: &mut theme,
                    surfaces: &mut surfaces,
                    ignored_windows: &mut ignored_windows,
                    desktop: &mut desktop,
                    tray: &tray,
                    sni_items: &sni_items,
                    all_apps: &mut all_apps,
                    pinned_apps: &mut pinned_apps,
                    telemetry_worker: &telemetry_worker,
                    app_worker: &app_worker,
                    telemetry: &telemetry,
                    renderer: &mut renderer,
                    tooltip: &mut tooltip,
                    active_popup: &mut active_popup,
                    popup_dirty: &mut popup_dirty,
                    shutdown: &shutdown,
                };
                handle_ipc_client(stream, &mut ctx);
            }
        }

        // Check non-blocking background worker generations (diff-checked!)
        let tel_gen = telemetry_worker.generation();
        if tel_gen != last_tel_gen {
            last_tel_gen = tel_gen;
            let next_tel = telemetry_worker.snapshot();
            let bar_changed = !telemetry.visually_eq(&next_tel);
            telemetry = next_tel;
            if bar_changed {
                for s in &mut surfaces {
                    s.dirty = true;
                }
            }
            if active_popup
                .as_ref()
                .is_some_and(|p| matches!(p.view, PopupView::Calendar))
            {
                popup_dirty = true;
            }
        }

        let app_gen = app_worker.generation();
        if app_gen != last_app_gen {
            last_app_gen = app_gen;
            all_apps = app_worker.apps();
            pinned_apps = resolve_pinned_list(&all_apps, &config);
            for s in &mut surfaces {
                s.dirty = true;
            }
            if active_popup
                .as_ref()
                .is_some_and(|p| matches!(p.view, PopupView::Launcher { .. }))
            {
                popup_dirty = true;
            }
        }

        let sni_gen = sni_host.generation();
        if sni_gen != last_sni_gen {
            last_sni_gen = sni_gen;
            sni_items = sni_host.items();
            if let Some(primary) = surfaces.first_mut() {
                primary.dirty = true;
            }
        }

        // Diff-checked clock tick (only repaints when formatted string actually changes!)
        if last_clock_check.elapsed() >= Duration::from_millis(500) {
            last_clock_check = Instant::now();
            let new_clock = format_clock(&config);
            if new_clock != clock_text {
                clock_text = new_clock;
                for s in &mut surfaces {
                    s.dirty = true;
                }
            }
        }

        // Non-intrusive click-outside auto-dismiss when any popup is open
        if let Some(pop) = &active_popup {
            if let Ok(cookie) = conn.query_pointer(root) {
                if let Ok(reply) = cookie.reply() {
                    let btn_down = (u16::from(reply.mask) & (0x100 | 0x200 | 0x400)) != 0;
                    if btn_down && !last_pointer_buttons_down {
                        let rx = i32::from(reply.root_x);
                        let ry = i32::from(reply.root_y);
                        let in_popup = pop.contains_root_point(rx, ry);
                        let in_any_bar = surfaces
                            .iter()
                            .any(|s| s.contains_root_point(&config, rx, ry));
                        if !in_popup && !in_any_bar {
                            if let Some(closed) = active_popup.take() {
                                closed.close(&conn);
                                for s in &mut surfaces {
                                    s.dirty = true;
                                }
                            }
                        }
                    }
                    last_pointer_buttons_down = btn_down;
                }
            }
        } else {
            last_pointer_buttons_down = false;
        }

        // Advance 60fps animations (hover fade, popup slide-in/scroll, tooltip glide)
        let dt_secs = last_frame.elapsed().as_secs_f32().clamp(0.001, 0.05);
        last_frame = Instant::now();

        let mut any_animating = false;
        for s in &mut surfaces {
            if s.tick_hover(dt_secs, config.animations) {
                any_animating = true;
            }
        }

        if let Some(pop) = active_popup.as_mut() {
            if pop.tick_animation(&conn, &visual) {
                popup_dirty = true;
            }
            if pop.is_animating() {
                any_animating = true;
            }
        }

        let _ = tooltip.tick(
            &conn,
            root,
            &visual,
            &atoms,
            &mut renderer,
            &theme,
            config.font_size,
            config.animations,
        );
        if tooltip.is_animating(config.animations) {
            any_animating = true;
        }

        // Repaint dirty bar surfaces
        let launcher_open = active_popup
            .as_ref()
            .is_some_and(|p| matches!(p.view, PopupView::Launcher { .. }));
        for (idx, surf) in surfaces.iter_mut().enumerate() {
            if !surf.dirty {
                continue;
            }
            let xembed_cnt = if idx == 0 { tray.icon_count() } else { 0 };
            let sni_cnt = if idx == 0 { sni_items.len() } else { 0 };
            surf.layout = build_surface_layout(
                &surf.monitor,
                &config,
                &desktop,
                pinned_apps.len(),
                xembed_cnt,
                sni_cnt,
                &telemetry,
                &clock_text,
            );
            if let Err(e) = renderer.render_and_blit_bar(
                &conn,
                surf.window,
                surf.gc,
                &visual,
                &surf.layout,
                &config,
                &theme,
                &desktop,
                &pinned_apps,
                if idx == 0 { &sni_items } else { &[] },
                &telemetry,
                &clock_text,
                &surf.hover_alphas,
                launcher_open,
                None,
            ) {
                tracing::warn!(error = %e, "X11 bar blit error");
                shutdown.store(true, Ordering::SeqCst);
                break;
            }
            if idx == 0 {
                tray.position_icons(&conn, surf.layout.xembed_tray_area);
            }
            surf.dirty = false;
        }

        // Repaint dirty popup
        if popup_dirty {
            if let Some(pop) = &active_popup {
                let _ = pop.render(
                    &conn,
                    &visual,
                    &mut renderer,
                    &all_apps,
                    &telemetry,
                    &theme,
                    config.font_size,
                );
            }
            popup_dirty = false;
        }

        // Compute exact sleep timeout: 16ms during active animation, else up to 500ms/1000ms!
        let mut wait = if any_animating {
            Duration::from_millis(16)
        } else if active_popup.is_some() {
            Duration::from_millis(80)
        } else {
            Duration::from_millis(500)
        };
        if let Some(deb) = tooltip.next_debounce_timeout() {
            wait = wait.min(deb);
        }
        if let Some(limit_ms) = opts.exit_after_ms {
            let rem = Duration::from_millis(limit_ms).saturating_sub(started_at.elapsed());
            wait = wait.min(rem);
        }

        #[cfg(unix)]
        wait_for_fds(&conn, &ipc_listener, wait);
        #[cfg(not(unix))]
        std::thread::sleep(wait.min(Duration::from_millis(50)));
    }

    // 11. Zero-leak teardown
    telemetry_worker.stop();
    app_worker.stop();
    sni_host.stop();
    tooltip.destroy(&conn);
    if let Some(pop) = active_popup.take() {
        pop.close(&conn);
    }
    tray.release_all(&conn, root);
    for surf in surfaces {
        surf.destroy(&conn);
    }
    visual.free(&conn);
    let _ = conn.flush();
    let _ = std::fs::remove_file(paths.socket_path());

    tracing::info!("smooth-panel exited cleanly");
    Ok(())
}

/// Safe Linux `poll(2)` multiplexing on both the X11 socket FD and the Unix IPC listener FD.
#[cfg(unix)]
fn wait_for_fds(
    conn: &RustConnection,
    ipc: &std::os::unix::net::UnixListener,
    timeout: Duration,
) {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    use std::os::fd::AsFd;

    let x11_fd = conn.stream().as_fd();
    let ipc_fd = ipc.as_fd();
    let mut fds = [
        PollFd::new(&x11_fd, PollFlags::IN),
        PollFd::new(&ipc_fd, PollFlags::IN),
    ];
    let ts = Timespec {
        tv_sec: timeout.as_secs() as _,
        tv_nsec: timeout.subsec_nanos() as _,
    };
    let _ = poll(&mut fds, Some(&ts));
}

#[allow(clippy::too_many_arguments)]
fn handle_x11_event<C: Connection>(
    ev: Event,
    conn: &C,
    root: u32,
    screen_num: usize,
    visual: &WindowVisual,
    atoms: &Atoms,
    config: &mut PanelConfig,
    theme: &mut Theme,
    surfaces: &mut Vec<PanelSurface>,
    ignored_windows: &mut HashSet<Window>,
    desktop: &mut DesktopState,
    tray: &mut SystemTray,
    sni_host: &SniHost,
    sni_items: &[SniItem],
    all_apps: &[DesktopApp],
    pinned_apps: &mut Vec<DesktopApp>,
    telemetry_worker: &TelemetryWorker,
    app_worker: &AppCatalogWorker,
    telemetry: &TelemetrySnapshot,
    renderer: &mut Renderer,
    tooltip: &mut TooltipController,
    active_popup: &mut Option<ActivePopup>,
    popup_dirty: &mut bool,
    shutdown: &Arc<AtomicBool>,
) {
    match ev {
        Event::Expose(e) => {
            if let Some(s) = surfaces.iter_mut().find(|s| s.window == e.window) {
                s.dirty = true;
            } else if active_popup.as_ref().is_some_and(|p| p.window == e.window) {
                *popup_dirty = true;
            }
        }
        Event::FocusOut(e) => {
            if let Some(pop) = active_popup.as_ref() {
                if pop.window == e.event && matches!(pop.view, PopupView::Launcher { .. }) {
                    if let Some(closed) = active_popup.take() {
                        closed.close(conn);
                        for s in surfaces.iter_mut() {
                            s.dirty = true;
                        }
                    }
                }
            }
        }
        Event::PropertyNotify(e) => {
            if e.window == root {
                if e.atom == atoms.net_client_list {
                    desktop.refresh_clients(
                        conn,
                        root,
                        ignored_windows,
                        atoms,
                        config.show_window_icons,
                    );
                    for s in surfaces.iter_mut() {
                        s.dirty = true;
                    }
                } else if e.atom == atoms.net_active_window {
                    let prev_active = desktop.active_window;
                    desktop.refresh_active_window(conn, root, atoms);
                    // Another desktop window took focus -> close any open popup automatically
                    if desktop.active_window != prev_active && desktop.active_window.is_some() {
                        if let Some(closed) = active_popup.take() {
                            closed.close(conn);
                        }
                    }
                    for s in surfaces.iter_mut() {
                        s.dirty = true;
                    }
                } else if e.atom == atoms.net_current_desktop
                    || e.atom == atoms.net_number_of_desktops
                    || e.atom == atoms.net_desktop_names
                {
                    desktop.refresh_workspaces(conn, root, atoms);
                    for s in surfaces.iter_mut() {
                        s.dirty = true;
                    }
                }
            } else if desktop.refresh_single_window(
                conn,
                root,
                e.window,
                atoms,
                e.atom,
                config.show_window_icons,
            ) {
                for s in surfaces.iter_mut() {
                    s.dirty = true;
                }
            }
        }
        Event::ConfigureNotify(e)
            if !ignored_windows.contains(&e.window)
                && e.window != root
                && config.monitor_windows_only
                && desktop.refresh_single_window(
                    conn,
                    root,
                    e.window,
                    atoms,
                    0,
                    config.show_window_icons,
                ) =>
        {
            for s in surfaces.iter_mut() {
                s.dirty = true;
            }
        }
        Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
            reconcile_monitors(
                conn,
                root,
                screen_num,
                visual,
                atoms,
                config,
                theme,
                surfaces,
                ignored_windows,
                desktop,
                pinned_apps.len(),
                tray.icon_count(),
                sni_items.len(),
                telemetry,
                &format_clock(config),
            );
        }
        Event::ClientMessage(cm) => {
            if let Some(primary) = surfaces.first_mut() {
                if tray.handle_client_message(conn, primary.window, atoms, &cm) {
                    primary.dirty = true;
                }
            }
        }
        Event::DestroyNotify(e) if tray.handle_window_removed(e.window) => {
            if let Some(primary) = surfaces.first_mut() {
                primary.dirty = true;
            }
        }
        Event::ReparentNotify(e)
            if surfaces.first().is_none_or(|p| e.parent != p.window)
                && tray.handle_window_removed(e.window) =>
        {
            if let Some(primary) = surfaces.first_mut() {
                primary.dirty = true;
            }
        }
        Event::MotionNotify(e) => {
            if let Some(idx) = surfaces.iter().position(|s| s.window == e.event) {
                let hit = surfaces[idx]
                    .layout
                    .hit_test(i32::from(e.event_x), i32::from(e.event_y));
                if hit != surfaces[idx].hovered {
                    surfaces[idx].hovered = hit;
                    surfaces[idx].dirty = true;
                }
                let tip = hit.and_then(|t| {
                    let r = surfaces[idx].layout.rect_of(t)?;
                    let (bx, _, _) = surfaces[idx].monitor.bar_geometry(
                        config.position,
                        config.height,
                        config.floating,
                    );
                    let content = build_tooltip_content(
                        t,
                        desktop,
                        pinned_apps,
                        sni_items,
                        telemetry,
                        config,
                    )?;
                    Some((t, bx + r.center_x(), content))
                });
                tooltip.set_hover(
                    config.show_tooltips,
                    active_popup.is_some(),
                    idx,
                    &surfaces[idx].monitor,
                    tip,
                    config.position,
                    config.height,
                    config.floating,
                );
            } else if let Some(pop) = active_popup.as_mut() {
                if pop.window == e.event
                    && pop.on_motion(i32::from(e.event_x), i32::from(e.event_y))
                {
                    *popup_dirty = true;
                }
            }
        }
        Event::LeaveNotify(e) => {
            if let Some(s) = surfaces.iter_mut().find(|s| s.window == e.event) {
                if s.hovered.is_some() {
                    s.hovered = None;
                    s.dirty = true;
                }
                tooltip.hide(conn);
            }
        }
        Event::KeyPress(e) => {
            if let Some(pop) = active_popup.as_mut() {
                let (changed, action) = pop.on_key(e.detail, u16::from(e.state), all_apps);
                if changed {
                    *popup_dirty = true;
                }
                if !matches!(action, PopupAction::None) {
                    apply_popup_action(
                        conn,
                        root,
                        screen_num,
                        visual,
                        atoms,
                        config,
                        theme,
                        surfaces,
                        ignored_windows,
                        desktop,
                        all_apps,
                        pinned_apps,
                        tray,
                        sni_items,
                        telemetry_worker,
                        app_worker,
                        telemetry,
                        renderer,
                        active_popup,
                        action,
                        shutdown,
                    );
                }
            }
        }
        Event::ButtonPress(e) => {
            tooltip.hide(conn);

            // Click inside an active popup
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
                            screen_num,
                            visual,
                            atoms,
                            config,
                            theme,
                            surfaces,
                            ignored_windows,
                            desktop,
                            all_apps,
                            pinned_apps,
                            tray,
                            sni_items,
                            telemetry_worker,
                            app_worker,
                            telemetry,
                            renderer,
                            active_popup,
                            action,
                            shutdown,
                        );
                    }
                    return;
                }
            }

            let Some(surf_idx) = surfaces.iter().position(|s| s.window == e.event) else {
                return;
            };
            let mon = surfaces[surf_idx].monitor.clone();
            let (bar_x, bar_y, _) =
                mon.bar_geometry(config.position, config.height, config.floating);
            let hit = surfaces[surf_idx]
                .layout
                .hit_test(i32::from(e.event_x), i32::from(e.event_y));

            let Some(target) = hit else {
                if let Some(pop) = active_popup.take() {
                    pop.close(conn);
                }
                // Right-click on empty taskbar space -> Quick Panel Settings menu!
                if e.detail == 3 {
                    if let Ok(pop) = ActivePopup::open(
                        conn,
                        root,
                        visual,
                        atoms,
                        &mon,
                        config.position,
                        config.height,
                        config.floating,
                        bar_x + i32::from(e.event_x),
                        PopupView::BarMenu {
                            position: config.position,
                            theme_name: config.theme.clone(),
                            floating: config.floating,
                            hover_item: None,
                        },
                        renderer,
                        all_apps,
                        telemetry,
                        theme,
                        config.font_size,
                        config.animations,
                    ) {
                        *active_popup = Some(pop);
                        *popup_dirty = false;
                    }
                }
                surfaces[surf_idx].dirty = true;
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
                        let anchor = bar_x + surfaces[surf_idx].layout.launcher.x;
                        if let Ok(pop) = ActivePopup::open(
                            conn,
                            root,
                            visual,
                            atoms,
                            &mon,
                            config.position,
                            config.height,
                            config.floating,
                            anchor,
                            PopupView::Launcher {
                                query: String::new(),
                                selected: 0,
                                scroll_px: 0.0,
                                target_scroll_px: 0.0,
                                category: None,
                                hover_cat: None,
                            },
                            renderer,
                            all_apps,
                            telemetry,
                            theme,
                            config.font_size,
                            config.animations,
                        ) {
                            *active_popup = Some(pop);
                        }
                    }
                    surfaces[surf_idx].dirty = true;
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
                    let _ = ewmh::close_window(conn, root, atoms, wid);
                }
                (HitTarget::Window(wid), 3) => {
                    if let Some(pop) = active_popup.take() {
                        pop.close(conn);
                    }
                    if let Some(win) = desktop.windows.iter().find(|w| w.id == wid) {
                        if let Ok(pop) = ActivePopup::open(
                            conn,
                            root,
                            visual,
                            atoms,
                            &mon,
                            config.position,
                            config.height,
                            config.floating,
                            bar_x + i32::from(e.event_x),
                            PopupView::WindowMenu {
                                window_id: wid,
                                title: win.title.clone(),
                                app_class: win.app_class.clone(),
                                minimized: win.minimized,
                                maximized: win.maximized,
                                above: win.above,
                                workspace_count: desktop.workspace_count,
                                current_desktop: win.desktop,
                                hover_item: None,
                            },
                            renderer,
                            all_apps,
                            telemetry,
                            theme,
                            config.font_size,
                            config.animations,
                        ) {
                            *active_popup = Some(pop);
                        }
                    }
                }
                (HitTarget::SniItem(idx), btn) => {
                    if let Some(item) = sni_items.get(idx) {
                        let rx = bar_x + i32::from(e.event_x);
                        let ry = bar_y + i32::from(e.event_y);
                        match btn {
                            1 => sni_host.send_action(SniAction::Activate {
                                service: item.service.clone(),
                                path: item.object_path.clone(),
                                x: rx,
                                y: ry,
                            }),
                            2 => sni_host.send_action(SniAction::SecondaryActivate {
                                service: item.service.clone(),
                                path: item.object_path.clone(),
                                x: rx,
                                y: ry,
                            }),
                            3 => sni_host.send_action(SniAction::ContextMenu {
                                service: item.service.clone(),
                                path: item.object_path.clone(),
                                x: rx,
                                y: ry,
                            }),
                            4 => sni_host.send_action(SniAction::Scroll {
                                service: item.service.clone(),
                                path: item.object_path.clone(),
                                delta: 1,
                            }),
                            5 => sni_host.send_action(SniAction::Scroll {
                                service: item.service.clone(),
                                path: item.object_path.clone(),
                                delta: -1,
                            }),
                            _ => {}
                        }
                    }
                }
                (HitTarget::Volume, 1) => telemetry_worker.toggle_mute(),
                (HitTarget::Volume, 4) => telemetry_worker.adjust_volume(5),
                (HitTarget::Volume, 5) => telemetry_worker.adjust_volume(-5),
                (HitTarget::Clock, 1) => {
                    let was_cal = active_popup
                        .as_ref()
                        .is_some_and(|p| matches!(p.view, PopupView::Calendar));
                    if let Some(pop) = active_popup.take() {
                        pop.close(conn);
                    }
                    if !was_cal {
                        let anchor = bar_x + surfaces[surf_idx].layout.clock.x - 40;
                        if let Ok(pop) = ActivePopup::open(
                            conn,
                            root,
                            visual,
                            atoms,
                            &mon,
                            config.position,
                            config.height,
                            config.floating,
                            anchor,
                            PopupView::Calendar,
                            renderer,
                            all_apps,
                            telemetry,
                            theme,
                            config.font_size,
                            config.animations,
                        ) {
                            *active_popup = Some(pop);
                        }
                    }
                    surfaces[surf_idx].dirty = true;
                }
                (HitTarget::Power, 1) => {
                    let was_pwr = active_popup
                        .as_ref()
                        .is_some_and(|p| matches!(p.view, PopupView::PowerMenu { .. }));
                    if let Some(pop) = active_popup.take() {
                        pop.close(conn);
                    }
                    if !was_pwr {
                        let anchor = surfaces[surf_idx]
                            .layout
                            .power
                            .map_or(bar_x + i32::from(mon.width) - 224, |r| {
                                bar_x + r.right() - 224
                            });
                        if let Ok(pop) = ActivePopup::open(
                            conn,
                            root,
                            visual,
                            atoms,
                            &mon,
                            config.position,
                            config.height,
                            config.floating,
                            anchor,
                            PopupView::PowerMenu { hover_item: None },
                            renderer,
                            all_apps,
                            telemetry,
                            theme,
                            config.font_size,
                            config.animations,
                        ) {
                            *active_popup = Some(pop);
                        }
                    }
                    surfaces[surf_idx].dirty = true;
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
    screen_num: usize,
    visual: &WindowVisual,
    atoms: &Atoms,
    config: &mut PanelConfig,
    theme: &mut Theme,
    surfaces: &mut Vec<PanelSurface>,
    ignored_windows: &mut HashSet<Window>,
    desktop: &DesktopState,
    all_apps: &[DesktopApp],
    pinned_apps: &mut Vec<DesktopApp>,
    tray: &SystemTray,
    sni_items: &[SniItem],
    telemetry_worker: &TelemetryWorker,
    app_worker: &AppCatalogWorker,
    telemetry: &TelemetrySnapshot,
    renderer: &mut Renderer,
    active_popup: &mut Option<ActivePopup>,
    action: PopupAction,
    shutdown: &Arc<AtomicBool>,
) {
    match action {
        PopupAction::None => return,
        PopupAction::Close => {}
        PopupAction::ReloadConfig => {
            reload_live_config(
                conn,
                root,
                screen_num,
                visual,
                atoms,
                config,
                theme,
                surfaces,
                ignored_windows,
                desktop,
                all_apps,
                pinned_apps,
                tray,
                sni_items,
                telemetry_worker,
                telemetry,
                renderer,
            );
        }
        PopupAction::RefreshApps => {
            renderer.clear_caches();
            app_worker.force_refresh();
        }
        PopupAction::TogglePosition => {
            let next = match config.position {
                PanelPosition::Top => "bottom",
                PanelPosition::Bottom => "top",
            };
            persist_setting("panel.position", TypedValue::String(next.to_string()));
            reload_live_config(
                conn,
                root,
                screen_num,
                visual,
                atoms,
                config,
                theme,
                surfaces,
                ignored_windows,
                desktop,
                all_apps,
                pinned_apps,
                tray,
                sni_items,
                telemetry_worker,
                telemetry,
                renderer,
            );
        }
        PopupAction::CycleTheme => {
            let idx = THEMES_CYCLE
                .iter()
                .position(|&t| t == config.theme)
                .unwrap_or(0);
            let next = THEMES_CYCLE[(idx + 1) % THEMES_CYCLE.len()];
            persist_setting("panel.theme", TypedValue::String(next.to_string()));
            reload_live_config(
                conn,
                root,
                screen_num,
                visual,
                atoms,
                config,
                theme,
                surfaces,
                ignored_windows,
                desktop,
                all_apps,
                pinned_apps,
                tray,
                sni_items,
                telemetry_worker,
                telemetry,
                renderer,
            );
        }
        PopupAction::ToggleFloating => {
            persist_setting("panel.floating", TypedValue::Bool(!config.floating));
            reload_live_config(
                conn,
                root,
                screen_num,
                visual,
                atoms,
                config,
                theme,
                surfaces,
                ignored_windows,
                desktop,
                all_apps,
                pinned_apps,
                tray,
                sni_items,
                telemetry_worker,
                telemetry,
                renderer,
            );
        }
        PopupAction::PinWindowApp(app_class) => {
            let spec = app_class.trim();
            if !spec.is_empty() {
                let mut list = config.pinned_apps.clone();
                if !list.iter().any(|x| x.eq_ignore_ascii_case(spec)) {
                    list.push(spec.to_string());
                    persist_setting("pinned.apps", TypedValue::List(list));
                    reload_live_config(
                        conn,
                        root,
                        screen_num,
                        visual,
                        atoms,
                        config,
                        theme,
                        surfaces,
                        ignored_windows,
                        desktop,
                        all_apps,
                        pinned_apps,
                        tray,
                        sni_items,
                        telemetry_worker,
                        telemetry,
                        renderer,
                    );
                }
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
    for s in surfaces.iter_mut() {
        s.dirty = true;
    }
}

fn persist_setting(key: &str, value: TypedValue) {
    if let Ok(def) = settings::require_def(key) {
        if let Ok(mut file) = SettingsFile::load_default() {
            file.set(def, value);
            let _ = file.save();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn reload_live_config<C: Connection>(
    conn: &C,
    root: u32,
    screen_num: usize,
    visual: &WindowVisual,
    atoms: &Atoms,
    config: &mut PanelConfig,
    theme: &mut Theme,
    surfaces: &mut Vec<PanelSurface>,
    ignored_windows: &mut HashSet<Window>,
    desktop: &DesktopState,
    all_apps: &[DesktopApp],
    pinned_apps: &mut Vec<DesktopApp>,
    tray: &SystemTray,
    sni_items: &[SniItem],
    telemetry_worker: &TelemetryWorker,
    telemetry: &TelemetrySnapshot,
    renderer: &mut Renderer,
) {
    let Ok(resolver) = Resolver::from_process() else {
        return;
    };
    *config = resolver.to_panel_config();
    *theme = Theme::by_name(&config.theme);
    *pinned_apps = resolve_pinned_list(all_apps, config);
    telemetry_worker.set_include_volume(config.show_volume);
    renderer.clear_caches();
    reconcile_monitors(
        conn,
        root,
        screen_num,
        visual,
        atoms,
        config,
        theme,
        surfaces,
        ignored_windows,
        desktop,
        pinned_apps.len(),
        tray.icon_count(),
        sni_items.len(),
        telemetry,
        &format_clock(config),
    );
}

#[allow(clippy::too_many_arguments)]
fn reconcile_monitors<C: Connection>(
    conn: &C,
    root: u32,
    screen_num: usize,
    visual: &WindowVisual,
    atoms: &Atoms,
    config: &PanelConfig,
    theme: &Theme,
    surfaces: &mut Vec<PanelSurface>,
    ignored_windows: &mut HashSet<Window>,
    desktop: &DesktopState,
    pinned_count: usize,
    xembed_tray_count: usize,
    sni_tray_count: usize,
    telemetry: &TelemetrySnapshot,
    clock_text: &str,
) {
    let screen = &conn.setup().roots[screen_num];
    let all_monitors = ewmh::discover_monitors(
        conn,
        root,
        screen.width_in_pixels,
        screen.height_in_pixels,
    );
    let desired = ewmh::pick_monitors(&all_monitors, &config.monitor);

    // Shrink extra surfaces if monitors were unplugged
    while surfaces.len() > desired.len() {
        if let Some(removed) = surfaces.pop() {
            ignored_windows.remove(&removed.window);
            removed.destroy(conn);
        }
    }

    // Update existing surfaces in place (keeps primary XEmbed tray parent stable!)
    for (idx, mon) in desired.iter().enumerate() {
        if let Some(surf) = surfaces.get_mut(idx) {
            surf.monitor = mon.clone();
            let _ = ewmh::configure_dock_window(
                conn,
                surf.window,
                atoms,
                &surf.monitor,
                config.position,
                config.height,
                config.floating,
            );
            surf.dirty = true;
        } else if let Ok(surf) = PanelSurface::create(
            conn,
            root,
            visual,
            atoms,
            mon.clone(),
            config,
            theme,
            desktop,
            pinned_count,
            if idx == 0 { xembed_tray_count } else { 0 },
            if idx == 0 { sni_tray_count } else { 0 },
            telemetry,
            clock_text,
        ) {
            ignored_windows.insert(surf.window);
            surfaces.push(surf);
        }
    }
    let _ = conn.flush();
}

fn build_tooltip_content(
    target: HitTarget,
    desktop: &DesktopState,
    pinned: &[DesktopApp],
    sni: &[SniItem],
    tel: &TelemetrySnapshot,
    _config: &PanelConfig,
) -> Option<TooltipContent> {
    match target {
        HitTarget::Launcher => Some(TooltipContent {
            title: "Applications".into(),
            subtitle: Some("Click or run `sp launcher` to search".into()),
        }),
        HitTarget::PinnedApp(idx) => {
            let app = pinned.get(idx)?;
            Some(TooltipContent {
                title: app.name.clone(),
                subtitle: app
                    .comment
                    .clone()
                    .or_else(|| Some("Pinned quick-launch app".into())),
            })
        }
        HitTarget::Workspace(idx) => {
            let summaries = desktop.workspace_summaries();
            let ws = summaries.get(idx as usize)?;
            Some(TooltipContent {
                title: format!("Workspace {}", ws.name),
                subtitle: Some(format!("{} window(s) · scroll to switch", ws.window_count)),
            })
        }
        HitTarget::Window(wid) => {
            let w = desktop.windows.iter().find(|w| w.id == wid)?;
            let mut tags = Vec::new();
            if !w.app_class.is_empty() {
                tags.push(w.app_class.clone());
            }
            if w.minimized {
                tags.push("Minimized".into());
            } else if w.active {
                tags.push("Active".into());
            }
            if w.desktop >= 0 {
                tags.push(format!("Workspace {}", w.desktop + 1));
            }
            Some(TooltipContent {
                title: w.title.clone(),
                subtitle: (!tags.is_empty()).then(|| tags.join(" · ")),
            })
        }
        HitTarget::SniItem(idx) => {
            let item = sni.get(idx)?;
            Some(TooltipContent {
                title: item.title.clone(),
                subtitle: Some("StatusNotifier tray · Right-click for menu".into()),
            })
        }
        HitTarget::SysMon => Some(TooltipContent {
            title: format!(
                "CPU {:.0}% · RAM {:.0}%",
                tel.cpu_percent.round(),
                tel.mem_percent.round()
            ),
            subtitle: Some(format!(
                "Memory {:.1} / {:.1} GiB",
                tel.mem_used_gib, tel.mem_total_gib
            )),
        }),
        HitTarget::Network => {
            let kind = match tel.network.kind {
                NetworkKind::Wifi => "Wi-Fi",
                NetworkKind::Ethernet => "Ethernet",
                NetworkKind::Offline => "Offline",
            };
            Some(TooltipContent {
                title: if tel.network.connected {
                    format!("{kind} ({})", tel.network.interface)
                } else {
                    "Network Disconnected".into()
                },
                subtitle: Some(if tel.network.connected {
                    "Link up".into()
                } else {
                    "No active network interface".into()
                }),
            })
        }
        HitTarget::Volume => {
            let vol = tel.volume?;
            Some(TooltipContent {
                title: if vol.muted {
                    format!("Volume {}% (Muted)", vol.percent)
                } else {
                    format!("Volume {}%", vol.percent)
                },
                subtitle: Some("Scroll to adjust · Click to mute".into()),
            })
        }
        HitTarget::Battery => {
            let bat = tel.battery.as_ref()?;
            Some(TooltipContent {
                title: format!("Battery {}%", bat.percent),
                subtitle: Some(if bat.charging {
                    "Charging / AC power".into()
                } else {
                    "Discharging".into()
                }),
            })
        }
        HitTarget::Clock => {
            let now = Local::now();
            let up_h = tel.uptime_secs / 3600;
            let up_m = (tel.uptime_secs % 3600) / 60;
            Some(TooltipContent {
                title: now.format("%Y-%m-%d  %A").to_string(),
                subtitle: Some(format!("Uptime {up_h}h {up_m}m · Click for calendar")),
            })
        }
        HitTarget::Power => Some(TooltipContent {
            title: "Session & Power".into(),
            subtitle: Some("Lock · Suspend · Logout · Reboot · Shutdown".into()),
        }),
    }
}

#[cfg(unix)]
struct IpcContext<'a, C: Connection> {
    conn: &'a C,
    root: u32,
    screen_num: usize,
    visual: &'a WindowVisual,
    atoms: &'a Atoms,
    display_name: &'a str,
    started_at: Instant,
    config: &'a mut PanelConfig,
    theme: &'a mut Theme,
    surfaces: &'a mut Vec<PanelSurface>,
    ignored_windows: &'a mut HashSet<Window>,
    desktop: &'a mut DesktopState,
    tray: &'a SystemTray,
    sni_items: &'a [SniItem],
    all_apps: &'a mut Arc<Vec<DesktopApp>>,
    pinned_apps: &'a mut Vec<DesktopApp>,
    telemetry_worker: &'a TelemetryWorker,
    app_worker: &'a AppCatalogWorker,
    telemetry: &'a TelemetrySnapshot,
    renderer: &'a mut Renderer,
    tooltip: &'a mut TooltipController,
    active_popup: &'a mut Option<ActivePopup>,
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
        Ok(IpcRequest::Status) => {
            let primary = ctx.surfaces.first();
            let mon_name = if ctx.surfaces.len() > 1 {
                format!("{} monitors", ctx.surfaces.len())
            } else {
                primary
                    .map(|s| s.monitor.name.clone())
                    .unwrap_or_else(|| "default".into())
            };
            let geom = primary
                .map(|s| {
                    let (bx, by, bw) = s.monitor.bar_geometry(
                        ctx.config.position,
                        ctx.config.height,
                        ctx.config.floating,
                    );
                    format!("{}x{}+{}+{}", bw, ctx.config.height, bx, by)
                })
                .unwrap_or_default();
            IpcResponse::Status(PanelStatus {
                version: env!("CARGO_PKG_VERSION").to_string(),
                pid: std::process::id(),
                uptime_secs: ctx.started_at.elapsed().as_secs(),
                display: ctx.display_name.to_string(),
                monitor: mon_name,
                geometry: geom,
                position: ctx.config.position.to_string(),
                theme: ctx.theme.name.to_string(),
                window_count: ctx.desktop.windows.len(),
                workspace_count: ctx.desktop.workspace_count as usize,
                active_workspace: ctx.desktop.current_workspace,
                tray_icon_count: ctx.tray.icon_count() + ctx.sni_items.len(),
                cpu_percent: ctx.telemetry.cpu_percent,
                mem_percent: ctx.telemetry.mem_percent,
            })
        }
        Ok(IpcRequest::Reload) => {
            ctx.app_worker.force_refresh();
            *ctx.all_apps = ctx.app_worker.apps();
            reload_live_config(
                ctx.conn,
                ctx.root,
                ctx.screen_num,
                ctx.visual,
                ctx.atoms,
                ctx.config,
                ctx.theme,
                ctx.surfaces,
                ctx.ignored_windows,
                ctx.desktop,
                ctx.all_apps,
                ctx.pinned_apps,
                ctx.tray,
                ctx.sni_items,
                ctx.telemetry_worker,
                ctx.telemetry,
                ctx.renderer,
            );
            IpcResponse::Ok {
                message: "reloaded configuration".to_string(),
            }
        }
        Ok(IpcRequest::ToggleLauncher) => {
            ctx.tooltip.hide(ctx.conn);
            if let Some(pop) = ctx.active_popup.take() {
                pop.close(ctx.conn);
            } else if let Some(primary) = ctx.surfaces.first() {
                let (bx, _, _) = primary.monitor.bar_geometry(
                    ctx.config.position,
                    ctx.config.height,
                    ctx.config.floating,
                );
                if let Ok(pop) = ActivePopup::open(
                    ctx.conn,
                    ctx.root,
                    ctx.visual,
                    ctx.atoms,
                    &primary.monitor,
                    ctx.config.position,
                    ctx.config.height,
                    ctx.config.floating,
                    bx + primary.layout.launcher.x,
                    PopupView::Launcher {
                        query: String::new(),
                        selected: 0,
                        scroll_px: 0.0,
                        target_scroll_px: 0.0,
                        category: None,
                        hover_cat: None,
                    },
                    ctx.renderer,
                    ctx.all_apps,
                    ctx.telemetry,
                    ctx.theme,
                    ctx.config.font_size,
                    ctx.config.animations,
                ) {
                    *ctx.active_popup = Some(pop);
                    *ctx.popup_dirty = false;
                }
            }
            for s in ctx.surfaces.iter_mut() {
                s.dirty = true;
            }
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

#[allow(clippy::too_many_arguments)]
fn build_surface_layout(
    monitor: &MonitorGeometry,
    config: &PanelConfig,
    desktop: &DesktopState,
    pinned_count: usize,
    xembed_tray_count: usize,
    sni_tray_count: usize,
    telemetry: &TelemetrySnapshot,
    clock_text: &str,
) -> BarLayout {
    let (_, _, bar_w) = monitor.bar_geometry(config.position, config.height, config.floating);
    let mon_filter = config.monitor_windows_only.then_some(monitor);
    let visible_ids: Vec<u32> = desktop
        .visible_windows_for(config.taskbar_all_workspaces, mon_filter)
        .into_iter()
        .map(|w| w.id)
        .collect();
    layout::compute(&LayoutInput {
        width: i32::from(bar_w),
        height: i32::from(config.height),
        config,
        pinned_count,
        workspace_count: desktop.workspace_count,
        window_ids: &visible_ids,
        xembed_tray_count,
        sni_tray_count,
        has_battery: telemetry.battery.is_some(),
        has_volume: telemetry.volume.is_some(),
        clock_text_len: clock_text.chars().count(),
    })
}
