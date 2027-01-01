//! Main X11 panel runtime (v0.3.0):
//! - True Linux `poll(2)` event-driven loop with exact clock minute-boundary sleep
//! - XInput2 `XI_RawButtonPress` zero-polling <1ms click-outside popup dismissal
//! - MIT-SHM dirty sub-rectangle partial blitting & in-place `BarLayout` reuse
//! - RandR auto-detected monitor refresh rate (60/120/144/240Hz) + `dt`-independent physics
//! - HiDPI fractional scaling (`Xft.dpi` auto-detect + `panel.scale`)
//! - Smooth gliding active workspace pill, window button width transitions, breathing urgent glow
//! - Smooth 75ms popup/tooltip fade-out & automatic offscreen buffer release
//! - IntelliHide / Always auto-hide sliding taskbar (with 2px edge trigger, zero polling)
//! - Drag-to-reorder taskbar windows and pinned apps
//! - Custom TOML themes, custom script widgets, rich Volume/SysMon/Network/Lunar Calendar popups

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
use chrono::{Local, Timelike};
use sp_core::desktop_entry::{self, AppCatalogWorker, DesktopApp};
#[cfg(unix)]
use sp_core::ipc::{IpcRequest, IpcResponse, PanelStatus};
use sp_core::paths::AppPaths;
use sp_core::settings::{
    self, AutoHideMode, IndicatorStyle, PanelConfig, PanelPosition, Resolver, SettingsFile,
    TypedValue,
};
use sp_core::single_instance::{self, LockOutcome};
use sp_core::telemetry::{NetworkKind, TelemetrySnapshot, TelemetryWorker};
use sp_core::widgets::{self, CustomWidgetState, CustomWidgetWorker};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as RandrExt};
use x11rb::protocol::xinput::{ConnectionExt as XInputExt, EventMask as XiEventMask, XIEventMask};
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask,
    Gcontext, Window, WindowClass,
};
use x11rb::protocol::Event;
#[cfg(unix)]
use x11rb::rust_connection::RustConnection;

use crate::atoms::Atoms;
use crate::ewmh::{self, DesktopState, MonitorGeometry};
use crate::layout::{self, BarLayout, HitTarget, LayoutInput, Rect};
use crate::popup::{self, ActivePopup, PopupAction};
use crate::render::{BarAnimState, PopupView, Renderer};
use crate::sni::{SniAction, SniHost, SniItem};
use crate::theme::Theme;
use crate::tooltip::{TooltipContent, TooltipController};
use crate::tray::SystemTray;
use crate::visual::WindowVisual;
use crate::x11_env;

/// Runtime options passed from `sp-cli`.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub wait_display: Duration,
    pub dump_png: Option<PathBuf>,
    pub exit_after_ms: Option<u64>,
}

/// Active drag-to-reorder state for taskbar window buttons or pinned apps.
#[derive(Debug, Clone, Copy)]
struct DragState {
    surf_idx: usize,
    target: HitTarget,
    start_x: i32,
    active: bool,
}

/// One docked taskbar window bound to a physical monitor.
struct PanelSurface {
    window: Window,
    gc: Gcontext,
    monitor: MonitorGeometry,
    layout: BarLayout,
    hovered: Option<HitTarget>,
    hover_alphas: HashMap<HitTarget, f32>,
    pointer_over: bool,
    /// Animated gliding workspace pill `(x, w)`.
    ws_pill: Option<(f32, f32)>,
    /// Animated per-window button widths for smooth open/resize transitions.
    win_anim_widths: HashMap<u32, f32>,
    /// Auto-hide slide progress (`0.0` = visible, `1.0` = hidden to 2px edge strip).
    hide_progress: f32,
    dirty_full: bool,
    dirty_rect: Option<Rect>,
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
        scale: f32,
        theme: &Theme,
        desktop: &DesktopState,
        window_order: &[u32],
        pinned_count: usize,
        xembed_tray_count: usize,
        sni_tray_count: usize,
        custom_widgets: &[CustomWidgetState],
        telemetry: &TelemetrySnapshot,
        clock_text: &str,
    ) -> Result<Self> {
        let bar_h = scaled_bar_height(config, scale);
        let (bx, by, bw) = monitor.bar_geometry(config.position, bar_h, config.floating);
        let win = conn.generate_id()?;
        let bar_mask = EventMask::EXPOSURE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::ENTER_WINDOW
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
            bar_h,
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
            bar_h,
            config.floating,
            config.autohide != AutoHideMode::Never,
        )?;
        conn.map_window(win)?;

        let mut layout = BarLayout::default();
        rebuild_surface_layout(
            &mut layout,
            &monitor,
            config,
            scale,
            desktop,
            window_order,
            None,
            pinned_count,
            xembed_tray_count,
            sni_tray_count,
            custom_widgets,
            telemetry,
            clock_text,
        );

        let ws_pill = layout
            .workspaces
            .iter()
            .find(|&&(idx, _)| idx == desktop.current_workspace)
            .map(|&(_, r)| (r.x as f32, r.w as f32));

        Ok(Self {
            window: win,
            gc,
            monitor,
            layout,
            hovered: None,
            hover_alphas: HashMap::new(),
            pointer_over: false,
            ws_pill,
            win_anim_widths: HashMap::new(),
            hide_progress: 0.0,
            dirty_full: true,
            dirty_rect: None,
        })
    }

    fn destroy<C: Connection>(self, conn: &C) {
        let _ = conn.free_gc(self.gc);
        let _ = conn.destroy_window(self.window);
    }

    fn mark_dirty_full(&mut self) {
        self.dirty_full = true;
        self.dirty_rect = None;
    }

    fn mark_dirty_rect(&mut self, r: Rect) {
        if self.dirty_full {
            return;
        }
        let padded = r.inflate(4);
        self.dirty_rect = Some(match self.dirty_rect {
            Some(prev) => prev.union(padded),
            None => padded,
        });
    }

    fn is_dirty(&self) -> bool {
        self.dirty_full || self.dirty_rect.is_some()
    }

    /// Advance refresh-rate-independent hover fade transitions. Marks ONLY animating button rects dirty!
    fn tick_hover(&mut self, dt_secs: f32, animations: bool) -> bool {
        let rate = 24.0f32;
        if let Some(h) = self.hovered {
            self.hover_alphas.entry(h).or_insert(0.0);
        }
        let mut active = false;
        let current = self.hovered;
        let mut dirty_targets = Vec::new();
        self.hover_alphas.retain(|&target, alpha| {
            let goal = if Some(target) == current { 1.0 } else { 0.0 };
            let diff = goal - *alpha;
            if diff.abs() > 0.008 {
                if animations {
                    let factor = 1.0 - (-rate * dt_secs).exp();
                    *alpha = (*alpha + diff * factor).clamp(0.0, 1.0);
                    if (*alpha - goal).abs() > 0.01 {
                        active = true;
                    } else {
                        *alpha = goal;
                    }
                } else {
                    *alpha = goal;
                }
                dirty_targets.push(target);
            } else if (*alpha - goal).abs() > 0.0 {
                *alpha = goal;
                dirty_targets.push(target);
            }
            *alpha > 0.001 || Some(target) == current
        });
        for t in dirty_targets {
            if let Some(r) = self.layout.rect_of(t) {
                self.mark_dirty_rect(r);
            } else {
                self.mark_dirty_full();
            }
        }
        active
    }

    /// Advance gliding active workspace pill animation. Returns `true` if still moving.
    fn tick_workspace_pill(&mut self, current_ws: u32, dt_secs: f32, animations: bool) -> bool {
        let Some(&(_, target_r)) = self
            .layout
            .workspaces
            .iter()
            .find(|&&(idx, _)| idx == current_ws)
        else {
            self.ws_pill = None;
            return false;
        };
        let tx = target_r.x as f32;
        let tw = target_r.w as f32;
        let (cx, cw) = match self.ws_pill {
            Some(v) => v,
            None => {
                self.ws_pill = Some((tx, tw));
                return false;
            }
        };
        let dx = tx - cx;
        let dw = tw - cw;
        if dx.abs() <= 0.4 && dw.abs() <= 0.4 {
            if cx != tx || cw != tw {
                self.ws_pill = Some((tx, tw));
                self.mark_ws_strip_dirty();
            }
            return false;
        }
        if animations {
            let factor = 1.0 - (-22.0 * dt_secs).exp();
            self.ws_pill = Some((cx + dx * factor, cw + dw * factor));
            self.mark_ws_strip_dirty();
            true
        } else {
            self.ws_pill = Some((tx, tw));
            self.mark_ws_strip_dirty();
            false
        }
    }

    fn mark_ws_strip_dirty(&mut self) {
        if let (Some((_, first)), Some((_, last))) =
            (self.layout.workspaces.first(), self.layout.workspaces.last())
        {
            self.mark_dirty_rect(first.union(*last));
        }
    }

    /// Advance smooth window button open/resize width transitions.
    fn tick_window_widths(&mut self, dt_secs: f32, animations: bool) -> bool {
        let target_w = self.layout.target_window_width;
        if target_w <= 1.0 {
            self.win_anim_widths.clear();
            return false;
        }
        let live: HashSet<u32> = self.layout.windows.iter().map(|&(id, _)| id).collect();
        self.win_anim_widths.retain(|id, _| live.contains(id));

        if !animations {
            for &id in &live {
                self.win_anim_widths.insert(id, target_w);
            }
            return false;
        }

        let factor = 1.0 - (-18.0 * dt_secs).exp();
        let mut animating = false;
        let mut changed = false;
        for &id in &live {
            let cur = self
                .win_anim_widths
                .entry(id)
                .or_insert_with(|| (target_w * 0.42).max(28.0));
            let diff = target_w - *cur;
            if diff.abs() > 0.6 {
                *cur += diff * factor;
                animating = true;
                changed = true;
            } else if (*cur - target_w).abs() > 0.0 {
                *cur = target_w;
                changed = true;
            }
        }
        if changed {
            self.mark_dirty_full();
        }
        animating
    }

    /// Advance smooth IntelliHide / Always auto-hide slide animation.
    fn tick_autohide<C: Connection>(
        &mut self,
        conn: &C,
        config: &PanelConfig,
        scale: f32,
        desktop: &DesktopState,
        popup_open: bool,
        dt_secs: f32,
    ) -> bool {
        let bar_h = scaled_bar_height(config, scale);
        let (bx, by, bw) = self
            .monitor
            .bar_geometry(config.position, bar_h, config.floating);

        let should_hide = match config.autohide {
            AutoHideMode::Never => false,
            AutoHideMode::Always => !self.pointer_over && !popup_open,
            AutoHideMode::IntelliHide => {
                !self.pointer_over
                    && !popup_open
                    && desktop.window_overlaps_rect(
                        bx,
                        by,
                        i32::from(bw),
                        i32::from(bar_h),
                        config.taskbar_all_workspaces,
                    )
            }
        };

        let goal = if should_hide { 1.0f32 } else { 0.0f32 };
        let diff = goal - self.hide_progress;
        if diff.abs() <= 0.004 {
            if (self.hide_progress - goal).abs() > 0.0 {
                self.hide_progress = goal;
                self.apply_slide_position(conn, config, bar_h, by);
            }
            return false;
        }

        if config.animations {
            let factor = 1.0 - (-16.0 * dt_secs).exp();
            self.hide_progress = (self.hide_progress + diff * factor).clamp(0.0, 1.0);
        } else {
            self.hide_progress = goal;
        }
        self.apply_slide_position(conn, config, bar_h, by);
        (goal - self.hide_progress).abs() > 0.004
    }

    fn apply_slide_position<C: Connection>(
        &self,
        conn: &C,
        config: &PanelConfig,
        bar_h: u16,
        visible_y: i32,
    ) {
        let extra = if config.floating {
            ewmh::FLOATING_MARGIN_Y
        } else {
            0
        };
        let max_slide = (i32::from(bar_h) + extra - 2).max(0) as f32;
        let offset = (max_slide * self.hide_progress).round() as i32;
        let y = match config.position {
            PanelPosition::Top => visible_y - offset,
            PanelPosition::Bottom => visible_y + offset,
        };
        let _ = conn.configure_window(self.window, &ConfigureWindowAux::new().y(y));
        let _ = conn.flush();
    }

    fn bar_root_rect(&self, config: &PanelConfig, scale: f32) -> (i32, i32, i32, i32) {
        let bar_h = scaled_bar_height(config, scale);
        let (bx, by, bw) = self
            .monitor
            .bar_geometry(config.position, bar_h, config.floating);
        (bx, by, i32::from(bw), i32::from(bar_h))
    }

    fn contains_root_point(&self, config: &PanelConfig, scale: f32, rx: i32, ry: i32) -> bool {
        let (x, y, w, h) = self.bar_root_rect(config, scale);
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

    // 2. Load configuration & custom/built-in theme
    let themes_dir = paths.themes_dir();
    let widgets_file = paths.widgets_file();
    let mut config = Resolver::from_process()?.to_panel_config();
    let mut theme = Theme::resolve(&config, &themes_dir);

    // 3. Connect to X11 (patiently waiting during Debian boot login race)
    let (conn, screen_num, display_name) = x11_env::connect_with_wait(opts.wait_display)?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let screen_w = screen.width_in_pixels;
    let screen_h = screen.height_in_pixels;

    let atoms = Atoms::intern(&conn, screen_num)?;
    let visual = WindowVisual::discover(&conn, screen_num, root, &atoms)?;
    let mut scale = resolve_scale(&conn, root, &config);

    // Subscribe to root EWMH + RandR hotplug + XInput2 zero-polling click-outside
    conn.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new()
            .event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
    )?;
    let _ = conn.randr_select_input(
        root,
        randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::OUTPUT_CHANGE,
    );
    let xinput2_enabled = enable_xinput2_raw_clicks(&conn, root);

    // 4. Start asynchronous background workers (zero UI main-thread blocking!)
    let telemetry_worker = TelemetryWorker::start(config.show_volume);
    let mut last_tel_gen = telemetry_worker.generation();
    let mut last_tel_detail_gen = telemetry_worker.detail_generation();
    let mut telemetry = telemetry_worker.snapshot();

    let app_worker = AppCatalogWorker::start();
    let mut last_app_gen = app_worker.generation();
    let mut all_apps = app_worker.apps();
    let mut pinned_apps = resolve_pinned_list(&all_apps, &config);

    let mut sni_host = SniHost::start(config.show_tray);
    let mut last_sni_gen = sni_host.generation();
    let mut sni_items = sni_host.items();

    let mut custom_worker = CustomWidgetWorker::start(widgets::load_widgets(&widgets_file));
    let mut last_custom_gen = custom_worker.generation();
    let mut custom_widgets = custom_worker.states();

    // 5. Discover monitors (with RandR refresh rates) and create docked bar surfaces
    let all_monitors = ewmh::discover_monitors(&conn, root, screen_w, screen_h);
    let selected_monitors = ewmh::pick_monitors(&all_monitors, &config.monitor);
    let mut desktop = DesktopState::new();
    let mut window_order: Vec<u32> = Vec::new();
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
            scale,
            &theme,
            &desktop,
            &window_order,
            pinned_apps.len(),
            0,
            if idx == 0 { sni_items.len() } else { 0 },
            &custom_widgets,
            &telemetry,
            &clock_text,
        )?;
        surfaces.push(surf);
    }
    conn.flush()?;

    let mut ignored_windows: HashSet<Window> = surfaces.iter().map(|s| s.window).collect();
    desktop.refresh_all(&conn, root, &ignored_windows, &atoms, config.show_window_icons);
    sync_window_order(&desktop, &mut window_order);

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

    // 9. Selective-font Renderer, Tooltip controller, and initial paint
    let started_at = Instant::now();
    let mut renderer = Renderer::with_font_family(&config.font_family);
    let mut tooltip = TooltipController::new();
    let mut active_popup: Option<ActivePopup> = None;
    let mut popup_dirty = false;
    let mut drag_state: Option<DragState> = None;
    let mut last_pointer_buttons_down = false;

    for (idx, surf) in surfaces.iter_mut().enumerate() {
        let xembed_cnt = if idx == 0 { tray.icon_count() } else { 0 };
        let sni_cnt = if idx == 0 { sni_items.len() } else { 0 };
        let dump_path = if idx == 0 {
            opts.dump_png.as_deref()
        } else {
            None
        };
        rebuild_surface_layout(
            &mut surf.layout,
            &surf.monitor,
            &config,
            scale,
            &desktop,
            &window_order,
            None,
            pinned_apps.len(),
            xembed_cnt,
            sni_cnt,
            &custom_widgets,
            &telemetry,
            &clock_text,
        );
        // Seed initial window widths so first paint starts at full width cleanly
        for &(wid, r) in &surf.layout.windows {
            surf.win_anim_widths.insert(wid, r.w as f32);
        }
        renderer.render_and_blit_bar(
            &conn,
            surf.window,
            surf.gc,
            &visual,
            &surf.layout,
            &config,
            &theme,
            &desktop,
            &all_apps,
            &pinned_apps,
            if idx == 0 { &sni_items } else { &[] },
            &custom_widgets,
            &telemetry,
            &clock_text,
            &surf.hover_alphas,
            false,
            BarAnimState {
                ws_pill: surf.ws_pill,
                time_secs: 0.0,
                drag_target: None,
            },
            None,
            dump_path,
        )?;
        if idx == 0 {
            tray.position_icons(&conn, surf.layout.xembed_tray_area);
        }
        surf.dirty_full = false;
        surf.dirty_rect = None;
    }

    if let Some(p) = &opts.dump_png {
        tracing::info!(path = %p.display(), "dumped panel frame PNG");
    }

    let max_hz = surfaces
        .iter()
        .map(|s| s.monitor.refresh_hz)
        .max()
        .unwrap_or(60);
    tracing::info!(
        display = %display_name,
        monitors = surfaces.len(),
        refresh_hz = max_hz,
        scale = scale,
        composited = visual.composited,
        xinput2 = xinput2_enabled,
        position = %config.position,
        theme = %theme.name,
        floating = config.floating,
        autohide = %config.autohide,
        "smooth-panel ready"
    );

    let mut last_frame = Instant::now();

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
                        &themes_dir,
                        &widgets_file,
                        &mut config,
                        &mut scale,
                        &mut theme,
                        &mut surfaces,
                        &mut ignored_windows,
                        &mut desktop,
                        &mut window_order,
                        &mut tray,
                        &mut sni_host,
                        &sni_items,
                        &mut custom_worker,
                        &custom_widgets,
                        &all_apps,
                        &mut pinned_apps,
                        &telemetry_worker,
                        &app_worker,
                        &telemetry,
                        &mut renderer,
                        &mut tooltip,
                        &mut active_popup,
                        &mut popup_dirty,
                        &mut drag_state,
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
                    themes_dir: &themes_dir,
                    widgets_file: &widgets_file,
                    display_name: &display_name,
                    started_at,
                    config: &mut config,
                    scale: &mut scale,
                    theme: &mut theme,
                    surfaces: &mut surfaces,
                    ignored_windows: &mut ignored_windows,
                    desktop: &mut desktop,
                    window_order: &mut window_order,
                    tray: &tray,
                    sni_host: &mut sni_host,
                    sni_items: &sni_items,
                    custom_worker: &mut custom_worker,
                    custom_widgets: &custom_widgets,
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
        let tel_detail_gen = telemetry_worker.detail_generation();
        if tel_gen != last_tel_gen || tel_detail_gen != last_tel_detail_gen {
            let bar_dirty_sig = tel_gen != last_tel_gen;
            last_tel_gen = tel_gen;
            last_tel_detail_gen = tel_detail_gen;
            let next_tel = telemetry_worker.snapshot();
            let bar_changed = bar_dirty_sig && !telemetry.visually_eq(&next_tel);
            telemetry = next_tel;
            if bar_changed {
                for s in &mut surfaces {
                    s.mark_dirty_full();
                }
            }
            if active_popup.as_ref().is_some_and(|p| {
                matches!(
                    p.view,
                    PopupView::Calendar { .. }
                        | PopupView::VolumePopup { .. }
                        | PopupView::SysMonPopup
                        | PopupView::NetworkPopup
                )
            }) {
                popup_dirty = true;
            }
        }

        let app_gen = app_worker.generation();
        if app_gen != last_app_gen {
            last_app_gen = app_gen;
            all_apps = app_worker.apps();
            pinned_apps = resolve_pinned_list(&all_apps, &config);
            for s in &mut surfaces {
                s.mark_dirty_full();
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
                primary.mark_dirty_full();
            }
        }

        let custom_gen = custom_worker.generation();
        if custom_gen != last_custom_gen {
            last_custom_gen = custom_gen;
            custom_widgets = custom_worker.states();
            for s in &mut surfaces {
                s.mark_dirty_full();
            }
        }

        // Exact diff-checked clock tick (dirty sub-rect when clock string length unchanged!)
        let new_clock = format_clock(&config);
        if new_clock != clock_text {
            let same_len = new_clock.chars().count() == clock_text.chars().count();
            clock_text = new_clock;
            for s in &mut surfaces {
                if same_len {
                    if let Some(cr) = s.layout.clock {
                        s.mark_dirty_rect(cr);
                    } else {
                        s.mark_dirty_full();
                    }
                } else {
                    s.mark_dirty_full();
                }
            }
        }

        // Fallback click-outside polling ONLY if XInput2 XI_RawButtonPress is unavailable
        if !xinput2_enabled {
            if let Some(pop) = &active_popup {
                if !pop.is_closing() {
                    if let Ok(cookie) = conn.query_pointer(root) {
                        if let Ok(reply) = cookie.reply() {
                            let btn_down =
                                (u16::from(reply.mask) & (0x100 | 0x200 | 0x400)) != 0;
                            if btn_down && !last_pointer_buttons_down {
                                let rx = i32::from(reply.root_x);
                                let ry = i32::from(reply.root_y);
                                let in_popup = pop.contains_root_point(rx, ry);
                                let in_any_bar = surfaces
                                    .iter()
                                    .any(|s| s.contains_root_point(&config, scale, rx, ry));
                                if !in_popup && !in_any_bar {
                                    request_close_popup(
                                        &mut active_popup,
                                        &conn,
                                        &mut renderer,
                                        &telemetry_worker,
                                    );
                                    for s in &mut surfaces {
                                        s.mark_dirty_full();
                                    }
                                }
                            }
                            last_pointer_buttons_down = btn_down;
                        }
                    }
                }
            } else {
                last_pointer_buttons_down = false;
            }
        }

        // Advance refresh-rate-independent animations
        let dt_secs = last_frame.elapsed().as_secs_f32().clamp(0.001, 0.05);
        last_frame = Instant::now();
        let anim_time_secs = started_at.elapsed().as_secs_f32();
        let popup_open = active_popup.is_some();

        let mut any_animating = false;
        let any_urgent = config.animations && desktop.windows.iter().any(|w| w.urgent);
        if any_urgent {
            any_animating = true;
            for s in &mut surfaces {
                let urgent_rects: Vec<Rect> = s
                    .layout
                    .windows
                    .iter()
                    .filter(|&&(wid, _)| desktop.windows.iter().any(|w| w.id == wid && w.urgent))
                    .map(|&(_, r)| r)
                    .collect();
                for r in urgent_rects {
                    s.mark_dirty_rect(r);
                }
            }
        }

        for s in &mut surfaces {
            if s.tick_hover(dt_secs, config.animations) {
                any_animating = true;
            }
            if s.tick_workspace_pill(desktop.current_workspace, dt_secs, config.animations) {
                any_animating = true;
            }
            if s.tick_window_widths(dt_secs, config.animations) {
                any_animating = true;
            }
            if s.tick_autohide(&conn, &config, scale, &desktop, popup_open, dt_secs) {
                any_animating = true;
            }
        }

        if let Some(pop) = active_popup.as_mut() {
            let tick = pop.tick_animation(&conn, &visual, dt_secs);
            if tick.finished_closing {
                if let Some(closed) = active_popup.take() {
                    closed.close(&conn);
                    renderer.release_popup_buffers();
                    telemetry_worker.set_detailed_mode(false);
                }
                for s in &mut surfaces {
                    s.mark_dirty_full();
                }
            } else {
                if tick.need_repaint {
                    popup_dirty = true;
                }
                if pop.is_animating() {
                    any_animating = true;
                }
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
            dt_secs,
        );
        if tooltip.is_animating(config.animations) {
            any_animating = true;
        }

        // Repaint dirty bar surfaces (in-place layout reuse + MIT-SHM partial sub-rect blit!)
        let launcher_open = active_popup
            .as_ref()
            .is_some_and(|p| matches!(p.view, PopupView::Launcher { .. }) && !p.is_closing());
        let active_drag_target = drag_state.and_then(|d| d.active.then_some(d.target));

        for (idx, surf) in surfaces.iter_mut().enumerate() {
            if !surf.is_dirty() {
                continue;
            }
            let xembed_cnt = if idx == 0 { tray.icon_count() } else { 0 };
            let sni_cnt = if idx == 0 { sni_items.len() } else { 0 };

            let blit_subrect = if surf.dirty_full {
                rebuild_surface_layout(
                    &mut surf.layout,
                    &surf.monitor,
                    &config,
                    scale,
                    &desktop,
                    &window_order,
                    Some(&surf.win_anim_widths),
                    pinned_apps.len(),
                    xembed_cnt,
                    sni_cnt,
                    &custom_widgets,
                    &telemetry,
                    &clock_text,
                );
                None
            } else {
                surf.dirty_rect
            };

            if let Err(e) = renderer.render_and_blit_bar(
                &conn,
                surf.window,
                surf.gc,
                &visual,
                &surf.layout,
                &config,
                &theme,
                &desktop,
                &all_apps,
                &pinned_apps,
                if idx == 0 { &sni_items } else { &[] },
                &custom_widgets,
                &telemetry,
                &clock_text,
                &surf.hover_alphas,
                launcher_open,
                BarAnimState {
                    ws_pill: surf.ws_pill,
                    time_secs: anim_time_secs,
                    drag_target: active_drag_target,
                },
                blit_subrect,
                None,
            ) {
                tracing::warn!(error = %e, "X11 bar blit error");
                shutdown.store(true, Ordering::SeqCst);
                break;
            }
            if idx == 0 && surf.dirty_full {
                tray.position_icons(&conn, surf.layout.xembed_tray_area);
            }
            surf.dirty_full = false;
            surf.dirty_rect = None;
        }

        // Repaint dirty popup
        if popup_dirty {
            if let Some(pop) = active_popup.as_mut() {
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

        // Compute exact sleep timeout:
        // - High-refresh frame pacing (1000/Hz ms) during active animation
        // - 80ms ONLY when popup open on servers without XInput2
        // - Exact next clock boundary (up to 60s!) capped at 2s for background worker sync when idle!
        let max_hz = surfaces
            .iter()
            .map(|s| s.monitor.refresh_hz)
            .max()
            .unwrap_or(60)
            .clamp(30, 240);
        let mut wait = if any_animating {
            Duration::from_micros(1_000_000 / u64::from(max_hz))
        } else if !xinput2_enabled && active_popup.is_some() {
            Duration::from_millis(80)
        } else if active_popup.as_ref().is_some_and(|p| {
            matches!(p.view, PopupView::SysMonPopup | PopupView::NetworkPopup)
        }) {
            Duration::from_millis(300)
        } else {
            next_clock_sleep(&config).min(Duration::from_secs(2))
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
    custom_worker.stop();
    tooltip.destroy(&conn);
    if let Some(pop) = active_popup.take() {
        pop.close(&conn);
    }
    renderer.detach_shm(&conn);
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

/// Enable XInput2 `XI_RawButtonPress` on the root window for zero-polling <1ms click-outside dismissal.
fn enable_xinput2_raw_clicks<C: Connection>(conn: &C, root: Window) -> bool {
    let Ok(cookie) = conn.xinput_xi_query_version(2, 0) else {
        return false;
    };
    let Ok(reply) = cookie.reply() else {
        return false;
    };
    if reply.major_version < 2 {
        return false;
    }
    // deviceid = 1 is `XIAllMasterDevices`
    let masks = [XiEventMask {
        deviceid: 1,
        mask: vec![XIEventMask::RAW_BUTTON_PRESS],
    }];
    conn.xinput_xi_select_events(root, &masks).is_ok()
}

/// Compute exact duration until the next formatted clock boundary (whole second or whole minute).
fn next_clock_sleep(config: &PanelConfig) -> Duration {
    let now = Local::now();
    let sub_ms = u64::from(now.nanosecond() / 1_000_000);
    if config.clock_show_seconds {
        Duration::from_millis(1015u64.saturating_sub(sub_ms).max(20))
    } else {
        let secs_left = u64::from(60u32.saturating_sub(now.second()));
        let ms = secs_left
            .saturating_mul(1000)
            .saturating_sub(sub_ms)
            .saturating_add(40);
        Duration::from_millis(ms.max(50))
    }
}

fn scaled_bar_height(config: &PanelConfig, scale: f32) -> u16 {
    ((f32::from(config.height) * scale.clamp(0.75, 3.0)).round() as u16).clamp(24, 160)
}

fn resolve_scale<C: Connection>(conn: &C, root: Window, config: &PanelConfig) -> f32 {
    config
        .explicit_scale()
        .unwrap_or_else(|| ewmh::detect_xft_scale(conn, root))
}

fn request_close_popup<C: Connection>(
    active_popup: &mut Option<ActivePopup>,
    conn: &C,
    renderer: &mut Renderer,
    telemetry_worker: &TelemetryWorker,
) {
    let immediate = match active_popup.as_mut() {
        Some(p) => p.begin_close(),
        None => return,
    };
    if immediate {
        if let Some(pop) = active_popup.take() {
            pop.close(conn);
            renderer.release_popup_buffers();
            telemetry_worker.set_detailed_mode(false);
        }
    }
}

fn close_popup_immediately<C: Connection>(
    active_popup: &mut Option<ActivePopup>,
    conn: &C,
    renderer: &mut Renderer,
    telemetry_worker: &TelemetryWorker,
) {
    if let Some(pop) = active_popup.take() {
        pop.close(conn);
        renderer.release_popup_buffers();
        telemetry_worker.set_detailed_mode(false);
    }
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

fn sync_window_order(desktop: &DesktopState, order: &mut Vec<u32>) {
    let live: HashSet<u32> = desktop.windows.iter().map(|w| w.id).collect();
    order.retain(|id| live.contains(id));
    for w in &desktop.windows {
        if !order.contains(&w.id) {
            order.push(w.id);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_x11_event<C: Connection>(
    ev: Event,
    conn: &C,
    root: u32,
    screen_num: usize,
    visual: &WindowVisual,
    atoms: &Atoms,
    themes_dir: &std::path::Path,
    widgets_file: &std::path::Path,
    config: &mut PanelConfig,
    scale: &mut f32,
    theme: &mut Theme,
    surfaces: &mut Vec<PanelSurface>,
    ignored_windows: &mut HashSet<Window>,
    desktop: &mut DesktopState,
    window_order: &mut Vec<u32>,
    tray: &mut SystemTray,
    sni_host: &mut SniHost,
    sni_items: &[SniItem],
    custom_worker: &mut CustomWidgetWorker,
    custom_widgets: &[CustomWidgetState],
    all_apps: &[DesktopApp],
    pinned_apps: &mut Vec<DesktopApp>,
    telemetry_worker: &TelemetryWorker,
    app_worker: &AppCatalogWorker,
    telemetry: &TelemetrySnapshot,
    renderer: &mut Renderer,
    tooltip: &mut TooltipController,
    active_popup: &mut Option<ActivePopup>,
    popup_dirty: &mut bool,
    drag_state: &mut Option<DragState>,
    shutdown: &Arc<AtomicBool>,
) {
    match ev {
        Event::XinputRawButtonPress(raw) => {
            // Ignore scroll wheel buttons (4/5/6/7)
            if raw.detail >= 4 {
                return;
            }
            if let Some(pop) = active_popup.as_ref() {
                if pop.is_closing() {
                    return;
                }
                if let Ok(Ok(r)) = conn.query_pointer(root).map(|c| c.reply()) {
                    let rx = i32::from(r.root_x);
                    let ry = i32::from(r.root_y);
                    let in_popup = pop.contains_root_point(rx, ry);
                    let in_any_bar = surfaces
                        .iter()
                        .any(|s| s.contains_root_point(config, *scale, rx, ry));
                    if !in_popup && !in_any_bar {
                        request_close_popup(active_popup, conn, renderer, telemetry_worker);
                        for s in surfaces.iter_mut() {
                            s.mark_dirty_full();
                        }
                    }
                }
            }
        }
        Event::Expose(e) => {
            if let Some(s) = surfaces.iter_mut().find(|s| s.window == e.window) {
                s.mark_dirty_full();
            } else if active_popup.as_ref().is_some_and(|p| p.window == e.window) {
                *popup_dirty = true;
            }
        }
        Event::FocusOut(e) => {
            if let Some(pop) = active_popup.as_ref() {
                if pop.window == e.event
                    && !pop.is_closing()
                    && matches!(pop.view, PopupView::Launcher { .. })
                {
                    request_close_popup(active_popup, conn, renderer, telemetry_worker);
                    for s in surfaces.iter_mut() {
                        s.mark_dirty_full();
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
                    sync_window_order(desktop, window_order);
                    for s in surfaces.iter_mut() {
                        s.mark_dirty_full();
                    }
                } else if e.atom == atoms.net_active_window {
                    let prev_active = desktop.active_window;
                    desktop.refresh_active_window(conn, root, atoms);
                    if desktop.active_window != prev_active && desktop.active_window.is_some() {
                        request_close_popup(active_popup, conn, renderer, telemetry_worker);
                    }
                    for s in surfaces.iter_mut() {
                        s.mark_dirty_full();
                    }
                } else if e.atom == atoms.net_current_desktop
                    || e.atom == atoms.net_number_of_desktops
                    || e.atom == atoms.net_desktop_names
                {
                    desktop.refresh_workspaces(conn, root, atoms);
                    for s in surfaces.iter_mut() {
                        s.mark_dirty_full();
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
                    s.mark_dirty_full();
                }
            }
        }
        Event::ConfigureNotify(e)
            if !ignored_windows.contains(&e.window)
                && e.window != root
                && (config.monitor_windows_only || config.autohide == AutoHideMode::IntelliHide)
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
                s.mark_dirty_full();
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
                *scale,
                theme,
                surfaces,
                ignored_windows,
                desktop,
                window_order,
                pinned_apps.len(),
                tray.icon_count(),
                sni_items.len(),
                custom_widgets,
                telemetry,
                &format_clock(config),
            );
        }
        Event::ClientMessage(cm) => {
            if let Some(primary) = surfaces.first_mut() {
                if tray.handle_client_message(conn, primary.window, atoms, &cm) {
                    primary.mark_dirty_full();
                }
            }
        }
        Event::DestroyNotify(e) if tray.handle_window_removed(e.window) => {
            if let Some(primary) = surfaces.first_mut() {
                primary.mark_dirty_full();
            }
        }
        Event::ReparentNotify(e)
            if surfaces.first().is_none_or(|p| e.parent != p.window)
                && tray.handle_window_removed(e.window) =>
        {
            if let Some(primary) = surfaces.first_mut() {
                primary.mark_dirty_full();
            }
        }
        Event::EnterNotify(e) => {
            if let Some(s) = surfaces.iter_mut().find(|s| s.window == e.event) {
                s.pointer_over = true;
            }
        }
        Event::MotionNotify(e) => {
            if let Some(idx) = surfaces.iter().position(|s| s.window == e.event) {
                surfaces[idx].pointer_over = true;
                let ex = i32::from(e.event_x);
                let ey = i32::from(e.event_y);

                // Handle live drag-to-reorder of window buttons or pinned apps
                if let Some(ds) = drag_state.as_mut() {
                    if ds.surf_idx == idx {
                        if !ds.active && (ex - ds.start_x).abs() > 6 {
                            ds.active = true;
                            tooltip.hide(conn, renderer);
                            surfaces[idx].mark_dirty_full();
                        }
                        if ds.active {
                            match ds.target {
                                HitTarget::Window(drag_wid) => {
                                    if let Some(HitTarget::Window(over_wid)) =
                                        surfaces[idx].layout.hit_test(ex, ey)
                                    {
                                        if over_wid != drag_wid {
                                            if let (Some(a), Some(b)) = (
                                                window_order.iter().position(|&id| id == drag_wid),
                                                window_order.iter().position(|&id| id == over_wid),
                                            ) {
                                                window_order.swap(a, b);
                                                surfaces[idx].mark_dirty_full();
                                            }
                                        }
                                    }
                                }
                                HitTarget::PinnedApp(drag_idx) => {
                                    if let Some(HitTarget::PinnedApp(over_idx)) =
                                        surfaces[idx].layout.hit_test(ex, ey)
                                    {
                                        if over_idx != drag_idx
                                            && drag_idx < pinned_apps.len()
                                            && over_idx < pinned_apps.len()
                                        {
                                            pinned_apps.swap(drag_idx, over_idx);
                                            if drag_idx < config.pinned_apps.len()
                                                && over_idx < config.pinned_apps.len()
                                            {
                                                config.pinned_apps.swap(drag_idx, over_idx);
                                            }
                                            ds.target = HitTarget::PinnedApp(over_idx);
                                            surfaces[idx].mark_dirty_full();
                                        }
                                    }
                                }
                                _ => {}
                            }
                            return;
                        }
                    }
                }

                let hit = surfaces[idx].layout.hit_test(ex, ey);
                if hit != surfaces[idx].hovered {
                    if let Some(old) = surfaces[idx].hovered {
                        if let Some(r) = surfaces[idx].layout.rect_of(old) {
                            surfaces[idx].mark_dirty_rect(r);
                        }
                    }
                    surfaces[idx].hovered = hit;
                    if let Some(new) = hit {
                        if let Some(r) = surfaces[idx].layout.rect_of(new) {
                            surfaces[idx].mark_dirty_rect(r);
                        }
                    }
                }
                let bar_h = scaled_bar_height(config, *scale);
                let tip = hit.and_then(|t| {
                    let r = surfaces[idx].layout.rect_of(t)?;
                    let (bx, _, _) =
                        surfaces[idx]
                            .monitor
                            .bar_geometry(config.position, bar_h, config.floating);
                    let content = build_tooltip_content(
                        t,
                        desktop,
                        pinned_apps,
                        sni_items,
                        custom_widgets,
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
                    bar_h,
                    config.floating,
                    *scale,
                    visual.composited,
                );
            } else if let Some(pop) = active_popup.as_mut() {
                if pop.window == e.event {
                    let (dirty, action) =
                        pop.on_motion(i32::from(e.event_x), i32::from(e.event_y), telemetry);
                    if dirty {
                        *popup_dirty = true;
                    }
                    if !matches!(action, PopupAction::None) {
                        apply_popup_action(
                            conn,
                            root,
                            screen_num,
                            visual,
                            atoms,
                            themes_dir,
                            widgets_file,
                            config,
                            scale,
                            theme,
                            surfaces,
                            ignored_windows,
                            desktop,
                            window_order,
                            all_apps,
                            pinned_apps,
                            tray,
                            sni_host,
                            sni_items,
                            custom_worker,
                            custom_widgets,
                            telemetry_worker,
                            app_worker,
                            telemetry,
                            renderer,
                            active_popup,
                            popup_dirty,
                            action,
                            shutdown,
                        );
                    }
                }
            }
        }
        Event::LeaveNotify(e) => {
            if let Some(s) = surfaces.iter_mut().find(|s| s.window == e.event) {
                s.pointer_over = false;
                if let Some(old) = s.hovered.take() {
                    if let Some(r) = s.layout.rect_of(old) {
                        s.mark_dirty_rect(r);
                    }
                }
                // Let TooltipController fade out smoothly on next tick instead of hard snap!
                let mon = s.monitor.clone();
                let bar_h = scaled_bar_height(config, *scale);
                tooltip.set_hover(
                    false,
                    false,
                    0,
                    &mon,
                    None,
                    config.position,
                    bar_h,
                    config.floating,
                    *scale,
                    visual.composited,
                );
            }
        }
        Event::ButtonRelease(e) => {
            if let Some(pop) = active_popup.as_mut() {
                if pop.window == e.event {
                    pop.on_button_release();
                    return;
                }
            }
            if e.detail == 1 {
                if let Some(ds) = drag_state.take() {
                    if ds.active {
                        if matches!(ds.target, HitTarget::PinnedApp(_)) {
                            persist_setting(
                                "pinned.apps",
                                TypedValue::List(config.pinned_apps.clone()),
                            );
                        }
                        if let Some(s) = surfaces.get_mut(ds.surf_idx) {
                            s.mark_dirty_full();
                        }
                        return;
                    }
                    // Not dragged -> execute normal left-click!
                    match ds.target {
                        HitTarget::Window(wid) => {
                            if let Some(win) = desktop.windows.iter().find(|w| w.id == wid) {
                                if win.active && !win.minimized {
                                    let _ = ewmh::minimize_window(conn, root, atoms, wid);
                                } else {
                                    let _ = ewmh::activate_window(conn, root, atoms, wid);
                                }
                            }
                        }
                        HitTarget::PinnedApp(idx) => {
                            if let Some(app) = pinned_apps.get(idx) {
                                let _ = app.launch();
                            }
                        }
                        _ => {}
                    }
                }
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
                        themes_dir,
                        widgets_file,
                        config,
                        scale,
                        theme,
                        surfaces,
                        ignored_windows,
                        desktop,
                        window_order,
                        all_apps,
                        pinned_apps,
                        tray,
                        sni_host,
                        sni_items,
                        custom_worker,
                        custom_widgets,
                        telemetry_worker,
                        app_worker,
                        telemetry,
                        renderer,
                        active_popup,
                        popup_dirty,
                        action,
                        shutdown,
                    );
                }
            }
        }
        Event::ButtonPress(e) => {
            tooltip.hide(conn, renderer);

            // Click inside an active popup
            if let Some(pop) = active_popup.as_mut() {
                if pop.window == e.event {
                    let action = pop.on_button(
                        e.detail,
                        i32::from(e.event_x),
                        i32::from(e.event_y),
                        all_apps,
                        telemetry,
                    );
                    *popup_dirty = true;
                    if !matches!(action, PopupAction::None) {
                        apply_popup_action(
                            conn,
                            root,
                            screen_num,
                            visual,
                            atoms,
                            themes_dir,
                            widgets_file,
                            config,
                            scale,
                            theme,
                            surfaces,
                            ignored_windows,
                            desktop,
                            window_order,
                            all_apps,
                            pinned_apps,
                            tray,
                            sni_host,
                            sni_items,
                            custom_worker,
                            custom_widgets,
                            telemetry_worker,
                            app_worker,
                            telemetry,
                            renderer,
                            active_popup,
                            popup_dirty,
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
            let bar_h = scaled_bar_height(config, *scale);
            let (bar_x, bar_y, _) = mon.bar_geometry(config.position, bar_h, config.floating);
            let hit = surfaces[surf_idx]
                .layout
                .hit_test(i32::from(e.event_x), i32::from(e.event_y));

            let Some(target) = hit else {
                close_popup_immediately(active_popup, conn, renderer, telemetry_worker);
                // Right-click on empty taskbar space -> Rich Live-Preview BarMenu!
                if e.detail == 3 {
                    if let Ok(pop) = ActivePopup::open(
                        conn,
                        root,
                        visual,
                        atoms,
                        &mon,
                        config.position,
                        bar_h,
                        config.floating,
                        *scale,
                        bar_x + i32::from(e.event_x),
                        PopupView::BarMenu {
                            position: config.position,
                            theme_name: theme.name.clone(),
                            floating: config.floating,
                            autohide: config.autohide,
                            indicator_style: config.indicator_style,
                            height: config.height,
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
                surfaces[surf_idx].mark_dirty_full();
                return;
            };

            match (target, e.detail) {
                (HitTarget::Launcher, 1) => {
                    let was_launcher = active_popup
                        .as_ref()
                        .is_some_and(|p| matches!(p.view, PopupView::Launcher { .. }) && !p.is_closing());
                    close_popup_immediately(active_popup, conn, renderer, telemetry_worker);
                    if !was_launcher {
                        let anchor = surfaces[surf_idx]
                            .layout
                            .launcher
                            .map_or(bar_x + 8, |r| bar_x + r.x);
                        if let Ok(pop) = ActivePopup::open(
                            conn,
                            root,
                            visual,
                            atoms,
                            &mon,
                            config.position,
                            bar_h,
                            config.floating,
                            *scale,
                            anchor,
                            PopupView::new_launcher(),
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
                    surfaces[surf_idx].mark_dirty_full();
                }
                (HitTarget::PinnedApp(idx), 1) => {
                    close_popup_immediately(active_popup, conn, renderer, telemetry_worker);
                    *drag_state = Some(DragState {
                        surf_idx,
                        target: HitTarget::PinnedApp(idx),
                        start_x: i32::from(e.event_x),
                        active: false,
                    });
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
                    close_popup_immediately(active_popup, conn, renderer, telemetry_worker);
                    *drag_state = Some(DragState {
                        surf_idx,
                        target: HitTarget::Window(wid),
                        start_x: i32::from(e.event_x),
                        active: false,
                    });
                }
                (HitTarget::Window(wid), 2) => {
                    let _ = ewmh::close_window(conn, root, atoms, wid);
                }
                (HitTarget::Window(wid), 3) => {
                    close_popup_immediately(active_popup, conn, renderer, telemetry_worker);
                    if let Some(win) = desktop.windows.iter().find(|w| w.id == wid) {
                        if let Ok(pop) = ActivePopup::open(
                            conn,
                            root,
                            visual,
                            atoms,
                            &mon,
                            config.position,
                            bar_h,
                            config.floating,
                            *scale,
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
                (HitTarget::CustomWidget(idx), 1) => {
                    if let Some(st) = custom_widgets.get(idx) {
                        custom_worker.click(&st.name, false);
                    }
                }
                (HitTarget::CustomWidget(idx), 3) => {
                    if let Some(st) = custom_widgets.get(idx) {
                        custom_worker.click(&st.name, true);
                    }
                }
                (HitTarget::SysMon, 1) => {
                    let was_sys = active_popup
                        .as_ref()
                        .is_some_and(|p| matches!(p.view, PopupView::SysMonPopup) && !p.is_closing());
                    close_popup_immediately(active_popup, conn, renderer, telemetry_worker);
                    if !was_sys {
                        telemetry_worker.set_detailed_mode(true);
                        let anchor = surfaces[surf_idx]
                            .layout
                            .sysmon
                            .map_or(bar_x + i32::from(e.event_x) - 120, |r| bar_x + r.center_x() - 150);
                        if let Ok(pop) = ActivePopup::open(
                            conn,
                            root,
                            visual,
                            atoms,
                            &mon,
                            config.position,
                            bar_h,
                            config.floating,
                            *scale,
                            anchor,
                            PopupView::SysMonPopup,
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
                (HitTarget::Network, 1) => {
                    let was_net = active_popup
                        .as_ref()
                        .is_some_and(|p| matches!(p.view, PopupView::NetworkPopup) && !p.is_closing());
                    close_popup_immediately(active_popup, conn, renderer, telemetry_worker);
                    if !was_net {
                        telemetry_worker.set_detailed_mode(true);
                        let anchor = surfaces[surf_idx]
                            .layout
                            .network
                            .map_or(bar_x + i32::from(e.event_x) - 130, |r| bar_x + r.center_x() - 130);
                        if let Ok(pop) = ActivePopup::open(
                            conn,
                            root,
                            visual,
                            atoms,
                            &mon,
                            config.position,
                            bar_h,
                            config.floating,
                            *scale,
                            anchor,
                            PopupView::NetworkPopup,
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
                (HitTarget::Volume, 1) => {
                    let was_vol = active_popup
                        .as_ref()
                        .is_some_and(|p| matches!(p.view, PopupView::VolumePopup { .. }) && !p.is_closing());
                    close_popup_immediately(active_popup, conn, renderer, telemetry_worker);
                    if !was_vol {
                        telemetry_worker.refresh_audio_sinks();
                        let anchor = surfaces[surf_idx]
                            .layout
                            .volume
                            .map_or(bar_x + i32::from(e.event_x) - 135, |r| bar_x + r.center_x() - 135);
                        if let Ok(pop) = ActivePopup::open(
                            conn,
                            root,
                            visual,
                            atoms,
                            &mon,
                            config.position,
                            bar_h,
                            config.floating,
                            *scale,
                            anchor,
                            PopupView::VolumePopup {
                                dragging: false,
                                hover_sink: None,
                                hover_mute: false,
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
                (HitTarget::Volume, 2) => telemetry_worker.toggle_mute(),
                (HitTarget::Volume, 4) => telemetry_worker.adjust_volume(5),
                (HitTarget::Volume, 5) => telemetry_worker.adjust_volume(-5),
                (HitTarget::Clock, 1) => {
                    let was_cal = active_popup
                        .as_ref()
                        .is_some_and(|p| matches!(p.view, PopupView::Calendar { .. }) && !p.is_closing());
                    close_popup_immediately(active_popup, conn, renderer, telemetry_worker);
                    if !was_cal {
                        let anchor = surfaces[surf_idx]
                            .layout
                            .clock
                            .map_or(bar_x + i32::from(e.event_x) - 140, |r| bar_x + r.center_x() - 147);
                        if let Ok(pop) = ActivePopup::open(
                            conn,
                            root,
                            visual,
                            atoms,
                            &mon,
                            config.position,
                            bar_h,
                            config.floating,
                            *scale,
                            anchor,
                            PopupView::new_calendar(),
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
                    surfaces[surf_idx].mark_dirty_full();
                }
                (HitTarget::Power, 1) => {
                    let was_pwr = active_popup
                        .as_ref()
                        .is_some_and(|p| matches!(p.view, PopupView::PowerMenu { .. }) && !p.is_closing());
                    close_popup_immediately(active_popup, conn, renderer, telemetry_worker);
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
                            bar_h,
                            config.floating,
                            *scale,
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
                    surfaces[surf_idx].mark_dirty_full();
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
    themes_dir: &std::path::Path,
    widgets_file: &std::path::Path,
    config: &mut PanelConfig,
    scale: &mut f32,
    theme: &mut Theme,
    surfaces: &mut Vec<PanelSurface>,
    ignored_windows: &mut HashSet<Window>,
    desktop: &DesktopState,
    window_order: &[u32],
    all_apps: &[DesktopApp],
    pinned_apps: &mut Vec<DesktopApp>,
    tray: &SystemTray,
    sni_host: &mut SniHost,
    sni_items: &[SniItem],
    custom_worker: &mut CustomWidgetWorker,
    custom_widgets: &[CustomWidgetState],
    telemetry_worker: &TelemetryWorker,
    app_worker: &AppCatalogWorker,
    telemetry: &TelemetrySnapshot,
    renderer: &mut Renderer,
    active_popup: &mut Option<ActivePopup>,
    popup_dirty: &mut bool,
    action: PopupAction,
    shutdown: &Arc<AtomicBool>,
) {
    let keep_open = action.keeps_popup_open();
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
                themes_dir,
                widgets_file,
                config,
                scale,
                theme,
                surfaces,
                ignored_windows,
                desktop,
                window_order,
                all_apps,
                pinned_apps,
                tray,
                sni_host,
                sni_items,
                custom_worker,
                custom_widgets,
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
                themes_dir,
                widgets_file,
                config,
                scale,
                theme,
                surfaces,
                ignored_windows,
                desktop,
                window_order,
                all_apps,
                pinned_apps,
                tray,
                sni_host,
                sni_items,
                custom_worker,
                custom_widgets,
                telemetry_worker,
                telemetry,
                renderer,
            );
        }
        PopupAction::CycleTheme => {
            let all_themes = Theme::list_available(themes_dir);
            let idx = all_themes
                .iter()
                .position(|t| t.eq_ignore_ascii_case(&config.theme))
                .unwrap_or(0);
            let next = all_themes[(idx + 1) % all_themes.len()].clone();
            persist_setting("panel.theme", TypedValue::String(next));
            reload_live_config(
                conn,
                root,
                screen_num,
                visual,
                atoms,
                themes_dir,
                widgets_file,
                config,
                scale,
                theme,
                surfaces,
                ignored_windows,
                desktop,
                window_order,
                all_apps,
                pinned_apps,
                tray,
                sni_host,
                sni_items,
                custom_worker,
                custom_widgets,
                telemetry_worker,
                telemetry,
                renderer,
            );
        }
        PopupAction::CycleAutoHide => {
            let next = match config.autohide {
                AutoHideMode::Never => "always",
                AutoHideMode::Always => "intellihide",
                AutoHideMode::IntelliHide => "never",
            };
            persist_setting("panel.autohide", TypedValue::String(next.to_string()));
            reload_live_config(
                conn,
                root,
                screen_num,
                visual,
                atoms,
                themes_dir,
                widgets_file,
                config,
                scale,
                theme,
                surfaces,
                ignored_windows,
                desktop,
                window_order,
                all_apps,
                pinned_apps,
                tray,
                sni_host,
                sni_items,
                custom_worker,
                custom_widgets,
                telemetry_worker,
                telemetry,
                renderer,
            );
        }
        PopupAction::CycleIndicatorStyle => {
            let next = match config.indicator_style {
                IndicatorStyle::Underline => "pill",
                IndicatorStyle::Pill => "dot",
                IndicatorStyle::Dot => "underline",
            };
            persist_setting("panel.indicator_style", TypedValue::String(next.to_string()));
            reload_live_config(
                conn,
                root,
                screen_num,
                visual,
                atoms,
                themes_dir,
                widgets_file,
                config,
                scale,
                theme,
                surfaces,
                ignored_windows,
                desktop,
                window_order,
                all_apps,
                pinned_apps,
                tray,
                sni_host,
                sni_items,
                custom_worker,
                custom_widgets,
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
                themes_dir,
                widgets_file,
                config,
                scale,
                theme,
                surfaces,
                ignored_windows,
                desktop,
                window_order,
                all_apps,
                pinned_apps,
                tray,
                sni_host,
                sni_items,
                custom_worker,
                custom_widgets,
                telemetry_worker,
                telemetry,
                renderer,
            );
        }
        PopupAction::AdjustHeight(delta) => {
            let next = (i32::from(config.height) + i32::from(delta)).clamp(24, 64) as u16;
            persist_setting("panel.height", TypedValue::U16(next));
            reload_live_config(
                conn,
                root,
                screen_num,
                visual,
                atoms,
                themes_dir,
                widgets_file,
                config,
                scale,
                theme,
                surfaces,
                ignored_windows,
                desktop,
                window_order,
                all_apps,
                pinned_apps,
                tray,
                sni_host,
                sni_items,
                custom_worker,
                custom_widgets,
                telemetry_worker,
                telemetry,
                renderer,
            );
        }
        PopupAction::SetVolume(pct) => telemetry_worker.set_volume(pct),
        PopupAction::AdjustVolume(delta) => telemetry_worker.adjust_volume(delta),
        PopupAction::ToggleMute => telemetry_worker.toggle_mute(),
        PopupAction::SetAudioSink(id) => telemetry_worker.set_default_sink(id),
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
                        themes_dir,
                        widgets_file,
                        config,
                        scale,
                        theme,
                        surfaces,
                        ignored_windows,
                        desktop,
                        window_order,
                        all_apps,
                        pinned_apps,
                        tray,
                        sni_host,
                        sni_items,
                        custom_worker,
                        custom_widgets,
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

    if keep_open {
        // Keep BarMenu live-synced when user clicks Theme / AutoHide / Indicator / Floating / Height!
        if let Some(pop) = active_popup.as_mut() {
            if let PopupView::BarMenu {
                position,
                theme_name,
                floating,
                autohide,
                indicator_style,
                height,
                ..
            } = &mut pop.view
            {
                *position = config.position;
                *theme_name = theme.name.clone();
                *floating = config.floating;
                *autohide = config.autohide;
                *indicator_style = config.indicator_style;
                *height = config.height;
            }
            *popup_dirty = true;
        }
    } else {
        request_close_popup(active_popup, conn, renderer, telemetry_worker);
    }

    for s in surfaces.iter_mut() {
        s.mark_dirty_full();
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
    themes_dir: &std::path::Path,
    widgets_file: &std::path::Path,
    config: &mut PanelConfig,
    scale: &mut f32,
    theme: &mut Theme,
    surfaces: &mut Vec<PanelSurface>,
    ignored_windows: &mut HashSet<Window>,
    desktop: &DesktopState,
    window_order: &[u32],
    all_apps: &[DesktopApp],
    pinned_apps: &mut Vec<DesktopApp>,
    tray: &SystemTray,
    sni_host: &mut SniHost,
    sni_items: &[SniItem],
    custom_worker: &mut CustomWidgetWorker,
    custom_widgets: &[CustomWidgetState],
    telemetry_worker: &TelemetryWorker,
    telemetry: &TelemetrySnapshot,
    renderer: &mut Renderer,
) {
    let Ok(resolver) = Resolver::from_process() else {
        return;
    };
    let prev_tray = config.show_tray;
    *config = resolver.to_panel_config();
    *scale = resolve_scale(conn, root, config);
    *theme = Theme::resolve(config, themes_dir);
    *pinned_apps = resolve_pinned_list(all_apps, config);
    telemetry_worker.set_include_volume(config.show_volume);
    if config.show_tray != prev_tray {
        sni_host.stop();
        *sni_host = SniHost::start(config.show_tray);
    }
    custom_worker.reload(widgets::load_widgets(widgets_file));
    renderer.set_font_family(&config.font_family);
    renderer.clear_caches();
    reconcile_monitors(
        conn,
        root,
        screen_num,
        visual,
        atoms,
        config,
        *scale,
        theme,
        surfaces,
        ignored_windows,
        desktop,
        window_order,
        pinned_apps.len(),
        tray.icon_count(),
        sni_items.len(),
        custom_widgets,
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
    scale: f32,
    theme: &Theme,
    surfaces: &mut Vec<PanelSurface>,
    ignored_windows: &mut HashSet<Window>,
    desktop: &DesktopState,
    window_order: &[u32],
    pinned_count: usize,
    xembed_tray_count: usize,
    sni_tray_count: usize,
    custom_widgets: &[CustomWidgetState],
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
    let bar_h = scaled_bar_height(config, scale);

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
            surf.hide_progress = 0.0;
            let _ = ewmh::configure_dock_window(
                conn,
                surf.window,
                atoms,
                &surf.monitor,
                config.position,
                bar_h,
                config.floating,
                config.autohide != AutoHideMode::Never,
            );
            surf.mark_dirty_full();
        } else if let Ok(surf) = PanelSurface::create(
            conn,
            root,
            visual,
            atoms,
            mon.clone(),
            config,
            scale,
            theme,
            desktop,
            window_order,
            pinned_count,
            if idx == 0 { xembed_tray_count } else { 0 },
            if idx == 0 { sni_tray_count } else { 0 },
            custom_widgets,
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
    custom_widgets: &[CustomWidgetState],
    tel: &TelemetrySnapshot,
    _config: &PanelConfig,
) -> Option<TooltipContent> {
    match target {
        HitTarget::Launcher => Some(TooltipContent {
            title: "Applications".into(),
            subtitle: Some("Click or `sp launcher` · 支持拼音首字母搜索".into()),
        }),
        HitTarget::PinnedApp(idx) => {
            let app = pinned.get(idx)?;
            Some(TooltipContent {
                title: app.name.clone(),
                subtitle: app
                    .comment
                    .clone()
                    .or_else(|| Some("Pinned app · drag to reorder".into())),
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
        HitTarget::CustomWidget(idx) => {
            let st = custom_widgets.get(idx)?;
            Some(TooltipContent {
                title: st.text.clone(),
                subtitle: Some(st.tooltip.clone()),
            })
        }
        HitTarget::SysMon => Some(TooltipContent {
            title: format!(
                "CPU {:.0}% · RAM {:.0}%",
                tel.cpu_percent.round(),
                tel.mem_percent.round()
            ),
            subtitle: Some(format!(
                "{:.1}/{:.1} GiB · Click for sparkline & top processes",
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
                subtitle: Some(if let Some(ip) = &tel.network.ipv4 {
                    format!("{ip} · Click for live throughput")
                } else if tel.network.connected {
                    "Link up · Click for details".into()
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
                subtitle: Some("Click for slider · Middle-click mute · Scroll ±5%".into()),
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
            let lunar_str = sp_core::lunar::full_date_string(now.date_naive());
            Some(TooltipContent {
                title: now.format("%Y-%m-%d  %A").to_string(),
                subtitle: Some(
                    lunar_str
                        .map(|l| format!("{l} · Click for calendar"))
                        .unwrap_or_else(|| "Click for calendar".into()),
                ),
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
    themes_dir: &'a std::path::Path,
    widgets_file: &'a std::path::Path,
    display_name: &'a str,
    started_at: Instant,
    config: &'a mut PanelConfig,
    scale: &'a mut f32,
    theme: &'a mut Theme,
    surfaces: &'a mut Vec<PanelSurface>,
    ignored_windows: &'a mut HashSet<Window>,
    desktop: &'a mut DesktopState,
    window_order: &'a mut Vec<u32>,
    tray: &'a SystemTray,
    sni_host: &'a mut SniHost,
    sni_items: &'a [SniItem],
    custom_worker: &'a mut CustomWidgetWorker,
    custom_widgets: &'a [CustomWidgetState],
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
            let bar_h = scaled_bar_height(ctx.config, *ctx.scale);
            let mon_name = if ctx.surfaces.len() > 1 {
                format!("{} monitors", ctx.surfaces.len())
            } else {
                primary
                    .map(|s| format!("{} ({}Hz)", s.monitor.name, s.monitor.refresh_hz))
                    .unwrap_or_else(|| "default".into())
            };
            let geom = primary
                .map(|s| {
                    let (bx, by, bw) = s.monitor.bar_geometry(
                        ctx.config.position,
                        bar_h,
                        ctx.config.floating,
                    );
                    format!("{bw}x{bar_h}+{bx}+{by}")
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
                theme: ctx.theme.name.clone(),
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
                ctx.themes_dir,
                ctx.widgets_file,
                ctx.config,
                ctx.scale,
                ctx.theme,
                ctx.surfaces,
                ctx.ignored_windows,
                ctx.desktop,
                ctx.window_order,
                ctx.all_apps,
                ctx.pinned_apps,
                ctx.tray,
                ctx.sni_host,
                ctx.sni_items,
                ctx.custom_worker,
                ctx.custom_widgets,
                ctx.telemetry_worker,
                ctx.telemetry,
                ctx.renderer,
            );
            IpcResponse::Ok {
                message: "reloaded configuration".to_string(),
            }
        }
        Ok(IpcRequest::ToggleLauncher) => {
            ctx.tooltip.hide(ctx.conn, ctx.renderer);
            if ctx.active_popup.is_some() {
                request_close_popup(
                    ctx.active_popup,
                    ctx.conn,
                    ctx.renderer,
                    ctx.telemetry_worker,
                );
            } else if let Some(primary) = ctx.surfaces.first() {
                let bar_h = scaled_bar_height(ctx.config, *ctx.scale);
                let (bx, _, _) = primary.monitor.bar_geometry(
                    ctx.config.position,
                    bar_h,
                    ctx.config.floating,
                );
                let anchor = primary.layout.launcher.map_or(bx + 8, |r| bx + r.x);
                if let Ok(pop) = ActivePopup::open(
                    ctx.conn,
                    ctx.root,
                    ctx.visual,
                    ctx.atoms,
                    &primary.monitor,
                    ctx.config.position,
                    bar_h,
                    ctx.config.floating,
                    *ctx.scale,
                    anchor,
                    PopupView::new_launcher(),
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
                s.mark_dirty_full();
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
fn rebuild_surface_layout(
    out: &mut BarLayout,
    monitor: &MonitorGeometry,
    config: &PanelConfig,
    scale: f32,
    desktop: &DesktopState,
    window_order: &[u32],
    win_anim_widths: Option<&HashMap<u32, f32>>,
    pinned_count: usize,
    xembed_tray_count: usize,
    sni_tray_count: usize,
    custom_widgets: &[CustomWidgetState],
    telemetry: &TelemetrySnapshot,
    clock_text: &str,
) {
    let bar_h = scaled_bar_height(config, scale);
    let (_, _, bar_w) = monitor.bar_geometry(config.position, bar_h, config.floating);
    let mon_filter = config.monitor_windows_only.then_some(monitor);
    let visible_set: HashSet<u32> = desktop
        .visible_windows_for(config.taskbar_all_workspaces, mon_filter)
        .into_iter()
        .map(|w| w.id)
        .collect();

    // Respect user drag-to-reorder sequence!
    let mut visible_ids: Vec<u32> = window_order
        .iter()
        .copied()
        .filter(|id| visible_set.contains(id))
        .collect();
    for w in &desktop.windows {
        if visible_set.contains(&w.id) && !visible_ids.contains(&w.id) {
            visible_ids.push(w.id);
        }
    }

    layout::compute_into(
        &LayoutInput {
            width: i32::from(bar_w),
            height: i32::from(bar_h),
            scale,
            config,
            pinned_count,
            workspace_count: desktop.workspace_count,
            window_ids: &visible_ids,
            win_anim_widths,
            xembed_tray_count,
            sni_tray_count,
            custom_widgets,
            has_battery: telemetry.battery.is_some(),
            has_volume: telemetry.volume.is_some(),
            clock_text_len: clock_text.chars().count(),
        },
        out,
    );
}
