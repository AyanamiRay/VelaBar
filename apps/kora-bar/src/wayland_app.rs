//! Live Wayland `zwlr_layer_shell_v1` + KWin Blur + Workspace/Window event handler for `KoraBar`.
//!
//! Eliminates:
//! - Double `/proc/stat` sampling (`cached_telemetry` is sampled strictly once per 1s tick!)
//! - Single-threaded self-connect 500ms stalls (broadcasts directly in-memory when hosting `fallback_hub`)
//! - IPC deafness when `kora-daemon` hosts the bus (polls non-blocking `IpcSubscription`)
//! - HiDPI coordinate mismatch & KWin `SetBlurRegions` per-second thrashing.

use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{Local, Timelike};
use kora_draw::canvas::CornerMaskTable;
use kora_draw::font_cache::MappedFontSet;
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_ipc::{
    BusEnvelope, BusMessage, IpcSubscription, KoraBusClient, KoraBusHub, OsdKind, ProgressState,
};
use kora_theme::lunar;
use kora_theme::palette::KoraTheme;
use kora_theme::paths::KoraPaths;
use kora_wl::{
    LayerAnchor, LayerKind, ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole,
    WaylandSurfaceApp, WindowEntry, WorkspaceEntry,
};

use crate::config::{BarConfig, BarEdge, BarStyle, WidgetsFile};
use crate::layout::{BarDisplayModel, BarLayout, ShellTaskIndicator};
use crate::render::render_bar_if_dirty;
use crate::telemetry::{SystemTelemetry, TelemetrySampler};

pub struct KoraBarWaylandApp {
    pub cfg: BarConfig,
    pub theme: KoraTheme,
    themes_dir: PathBuf,
    atlas: GlyphAtlas,
    corners: CornerMaskTable,
    sampler: TelemetrySampler,
    cached_telemetry: SystemTelemetry,
    fallback_hub: Option<KoraBusHub>,
    ipc_sub: Option<IpcSubscription>,
    _sni_watcher: Option<zbus::blocking::Connection>,
    session_dbus: Option<zbus::blocking::Connection>,
    bus_client: KoraBusClient,
    windows: Vec<WindowEntry>,
    workspaces: Vec<WorkspaceEntry>,
    mpris_title: Option<String>,
    mpris_tick_div: u8,
    widget_defs: WidgetsFile,
    widget_texts: Vec<String>,
    widget_tick_div: u8,
    shell_progress: Option<ShellTaskIndicator>,
    caffeine_active: bool,
    screencast_active: bool,
    volume_pct: u8,
    muted: bool,
    scroll_accum_y: f64,
    last_hash: Option<u64>,
    last_blur_layout: Option<(i32, bool)>,
    last_width: i32,
    last_height: i32,
    dpms_asleep: bool,
}

impl KoraBarWaylandApp {
    pub fn new(paths: &KoraPaths, cfg: BarConfig) -> Self {
        let fonts = MappedFontSet::load_or_discover(&paths.font_cache_file(), &cfg.font_family);
        let fallback_hub = KoraBusHub::bind(paths.bus_socket()).ok();
        let bus_client = KoraBusClient::new(paths.bus_socket(), "kora-bar");
        let sni_watcher = crate::services::try_claim_sni_watcher();
        let session_dbus = zbus::blocking::Connection::session().ok();
        let (volume_pct, muted) = crate::services::query_pipewire_volume().unwrap_or((65, false));
        let theme = KoraTheme::resolve(
            &cfg.theme_name,
            &paths.themes_dir(),
            cfg.theme == kora_theme::palette::ThemeMode::Light,
            92,
            false,
        );
        let widget_defs = WidgetsFile::load_or_default(&paths.widgets_config());
        let mut sampler = TelemetrySampler::new();
        let cached_telemetry = sampler.sample();

        let mut app = Self {
            last_height: cfg.height_px as i32,
            themes_dir: paths.themes_dir(),
            cfg,
            theme,
            atlas: GlyphAtlas::new(fonts),
            corners: CornerMaskTable::new(),
            sampler,
            cached_telemetry,
            fallback_hub,
            ipc_sub: None,
            _sni_watcher: sni_watcher,
            session_dbus,
            bus_client,
            windows: Vec::new(),
            workspaces: Vec::new(),
            mpris_title: None,
            mpris_tick_div: 0,
            widget_defs,
            widget_texts: Vec::new(),
            widget_tick_div: 0,
            shell_progress: None,
            caffeine_active: false,
            screencast_active: false,
            volume_pct,
            muted,
            scroll_accum_y: 0.0,
            last_hash: None,
            last_blur_layout: None,
            last_width: 1920,
            dpms_asleep: false,
        };

        // If `kora-daemon` already owns `bus.sock`, subscribe as a non-blocking client!
        if app.fallback_hub.is_none() {
            app.try_reconnect_ipc();
        }
        app
    }

    fn try_reconnect_ipc(&mut self) {
        if let Ok((sub, snap)) = self.bus_client.subscribe_nonblocking() {
            self.ipc_sub = Some(sub);
            self.handle_bus_message(snap.message);
        }
    }

    /// Emit a bus event without ever self-deadlocking when `KoraBar` hosts `fallback_hub`.
    fn emit_bus(&self, msg: BusMessage) {
        if let Some(hub) = &self.fallback_hub {
            hub.broadcast(&BusEnvelope::new("kora-bar", msg));
        } else {
            let client = self.bus_client.clone();
            let _ = std::thread::spawn(move || {
                let _ = client.send(msg);
            });
        }
    }

    fn apply_theme_sync(
        &mut self,
        theme: kora_theme::palette::ThemeMode,
        theme_name: &str,
        accent_start: [u8; 4],
        accent_end: [u8; 4],
    ) {
        self.theme = if !theme_name.trim().is_empty() {
            KoraTheme::resolve(
                theme_name,
                &self.themes_dir,
                theme == kora_theme::palette::ThemeMode::Light,
                92,
                false,
            )
        } else {
            KoraTheme::for_mode(theme)
        };
        if accent_start[3] > 0 {
            self.theme.accent_start = accent_start;
        }
        if accent_end[3] > 0 {
            self.theme.accent_end = accent_end;
        }
        self.last_hash = None;
    }

    fn handle_bus_message(&mut self, msg: BusMessage) -> bool {
        match msg {
            BusMessage::StateSnapshot {
                theme,
                theme_name,
                accent_start,
                accent_end,
                screencast_active,
                ..
            } => {
                self.apply_theme_sync(theme, &theme_name, accent_start, accent_end);
                self.screencast_active = screencast_active;
            }
            BusMessage::AppearanceSync {
                theme,
                theme_name,
                accent_start,
                accent_end,
                ..
            } => {
                self.apply_theme_sync(theme, &theme_name, accent_start, accent_end);
            }
            BusMessage::ScreencastState { active, .. } => {
                self.screencast_active = active;
            }
            BusMessage::ProgressUpdate {
                title,
                percent,
                state,
                ..
            } => {
                self.shell_progress = if state == ProgressState::Cleared {
                    None
                } else {
                    Some(ShellTaskIndicator {
                        title,
                        percent,
                        state,
                    })
                };
            }
            BusMessage::VaultLockAll { .. } => {
                self.dpms_asleep = true;
            }
            BusMessage::SensitiveModalActive { active: false, .. } => {
                self.dpms_asleep = false;
            }
            BusMessage::Shutdown => return true,
            _ => {}
        }
        false
    }

    #[must_use]
    pub fn surface_role(&self) -> SurfaceRole {
        let anchor = match self.cfg.edge {
            BarEdge::Top => LayerAnchor::TOP_BAR,
            BarEdge::Bottom => LayerAnchor::BOTTOM_BAR,
        };
        SurfaceRole::Layer {
            namespace: "kora-bar".into(),
            layer: LayerKind::Top,
            anchor,
            width: 0,
            height: self.cfg.height_px,
            exclusive_zone: self.cfg.height_px as i32,
            exclusive_keyboard: false,
            click_through: false,
            request_blur: true,
        }
    }

    /// Build immutable display model from cached telemetry (safe to call multiple times per tick!).
    fn build_model(&self, width: i32, height: i32) -> BarDisplayModel {
        let now = Local::now();
        let clock_label = format!("{:02}:{:02}", now.hour(), now.minute());
        let lunar_label = self
            .cfg
            .show_lunar
            .then(|| lunar::short_label(now.date_naive()).map(String::from))
            .flatten();
        let t = &self.cached_telemetry;

        let workspaces = if self.workspaces.is_empty() {
            vec![("1".into(), true), ("2".into(), false), ("3".into(), false)]
        } else {
            self.workspaces
                .iter()
                .map(|w| (w.name.clone(), w.active))
                .collect()
        };

        let active_window_title = self
            .windows
            .iter()
            .find(|w| w.active)
            .or_else(|| self.windows.first())
            .map(|w| {
                if !w.title.is_empty() {
                    w.title.clone()
                } else {
                    w.app_id.clone()
                }
            });

        BarDisplayModel {
            width,
            height,
            workspaces,
            active_window_title,
            mpris_title: self.mpris_title.clone(),
            shell_progress: self.shell_progress.clone(),
            clock_label,
            lunar_label,
            cpu_pct: t.cpu_percent,
            mem_pct: t.mem_percent,
            volume_pct: self.volume_pct,
            muted: self.muted,
            battery_pct: t.battery_percent,
            screencast_active: self.screencast_active,
            caffeine_active: self.caffeine_active,
            dnd_active: self.screencast_active,
            pomodoro_secs_left: None,
            ssh_active_count: 0,
            widget_texts: self.widget_texts.clone(),
        }
    }
}

impl WaylandSurfaceApp for KoraBarWaylandApp {
    fn on_event(&mut self, ev: SurfaceEvent, cmds: &mut Vec<SurfaceCommand>) {
        match ev {
            SurfaceEvent::Configured { width, height, .. } => {
                self.last_width = (width as i32).max(320);
                self.last_height = (height as i32).max(28);
                self.last_hash = None;
                self.last_blur_layout = None;
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::WindowsChanged(list) => {
                self.windows = list;
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::WorkspacesChanged(list) => {
                self.workspaces = list;
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::PointerButton {
                button,
                pressed: true,
                x,
                ..
            } => {
                let px = x as i32;
                let model = self.build_model(self.last_width, self.last_height);
                let layout = BarLayout::compute(&self.cfg, self.last_width, &model);
                if button == 272 {
                    let brand_start = layout.left_island.x + 6;
                    let ws_start = layout.left_island.x + 34;
                    if px >= brand_start && px < ws_start {
                        let _ = crate::spawn::spawn_decoupled_app("kora-launch", &["open".into()]);
                    } else if px >= ws_start && px < layout.left_island.right() {
                        let ws_idx = ((px - ws_start) / 28) as usize;
                        if let Some(ws) = self.workspaces.get(ws_idx) {
                            cmds.push(SurfaceCommand::ActivateWorkspace(ws.id.clone()));
                        }
                    } else if self.cfg.show_ai_button
                        && px >= layout.right_island.right() - 40
                        && px <= layout.right_island.right()
                    {
                        let _ = crate::spawn::spawn_decoupled_app("kora-ai", &["drawer".into()]);
                    }
                } else if button == 274 {
                    crate::services::toggle_pipewire_mute();
                    self.muted = !self.muted;
                    self.emit_bus(BusMessage::OsdShow {
                        kind: OsdKind::Volume,
                        label: "Volume".into(),
                        value: self.volume_pct,
                        muted: self.muted,
                    });
                    cmds.push(SurfaceCommand::Redraw);
                } else if button == 273 {
                    self.caffeine_active = !self.caffeine_active;
                    cmds.push(SurfaceCommand::SetIdleInhibit(self.caffeine_active));
                    cmds.push(SurfaceCommand::Redraw);
                }
            }
            SurfaceEvent::PointerScroll { delta_y } => {
                self.scroll_accum_y += delta_y;
                if self.scroll_accum_y.abs() >= 8.0 {
                    if self.scroll_accum_y < 0.0 {
                        crate::services::adjust_pipewire_volume(5);
                        self.volume_pct = self.volume_pct.saturating_add(5).min(100);
                    } else {
                        crate::services::adjust_pipewire_volume(-5);
                        self.volume_pct = self.volume_pct.saturating_sub(5);
                    }
                    self.scroll_accum_y = 0.0;
                    self.emit_bus(BusMessage::OsdShow {
                        kind: OsdKind::Volume,
                        label: "Volume".into(),
                        value: self.volume_pct,
                        muted: self.muted,
                    });
                    cmds.push(SurfaceCommand::Redraw);
                }
            }
            SurfaceEvent::WakeupFd => {
                if let Some(sub) = &mut self.ipc_sub {
                    let msgs = sub.poll_messages();
                    let dead = sub.is_disconnected();
                    if dead {
                        self.ipc_sub = None;
                    }
                    let mut should_exit = false;
                    for env in msgs {
                        if self.handle_bus_message(env.message) {
                            should_exit = true;
                        }
                    }
                    if should_exit {
                        cmds.push(SurfaceCommand::Exit);
                    } else {
                        cmds.push(SurfaceCommand::Redraw);
                    }
                }
            }
            SurfaceEvent::CloseRequested => cmds.push(SurfaceCommand::Exit),
            _ => {}
        }
    }

    fn extra_wakeup_fds(&self) -> Vec<OwnedFd> {
        self.ipc_sub
            .as_ref()
            .and_then(|s| s.try_clone_fd().ok())
            .into_iter()
            .collect()
    }

    fn on_tick(&mut self, _now: Instant, cmds: &mut Vec<SurfaceCommand>) {
        // 1. Poll IPC (either hosted `fallback_hub` or non-blocking subscriber to `kora-daemon`)
        let mut incoming = Vec::new();
        if let Some(hub) = &self.fallback_hub {
            let (msgs, stop) = hub.poll_once();
            if stop {
                cmds.push(SurfaceCommand::Exit);
                return;
            }
            incoming = msgs;
        } else if let Some(sub) = &mut self.ipc_sub {
            incoming = sub.poll_messages();
            if sub.is_disconnected() {
                self.ipc_sub = None;
            }
        } else {
            self.try_reconnect_ipc();
        }

        for env in incoming {
            if self.handle_bus_message(env.message) {
                cmds.push(SurfaceCommand::Exit);
                return;
            }
        }

        if self.dpms_asleep {
            return;
        }

        // 2. Sample `/proc` & `/sys` telemetry EXACTLY ONCE per 1-second tick!
        self.cached_telemetry = self.sampler.sample();

        self.mpris_tick_div = self.mpris_tick_div.wrapping_add(1);
        if self.mpris_tick_div.is_multiple_of(3) {
            if let Some(conn) = &self.session_dbus {
                self.mpris_title = crate::services::query_mpris_playing_title_on(conn);
            }
        }

        if !self.widget_defs.widgets.is_empty() {
            self.widget_tick_div = self.widget_tick_div.wrapping_add(1);
            if self.widget_tick_div == 1 || self.widget_tick_div.is_multiple_of(10) {
                self.widget_texts = self
                    .widget_defs
                    .widgets
                    .iter()
                    .take(2)
                    .map(|w| WidgetsFile::evaluate_widget(w).text)
                    .filter(|s| !s.is_empty())
                    .collect();
            }
        }

        // 3. Sync KWin multi-island blur regions strictly in logical coordinates
        let model = self.build_model(self.last_width, self.last_height);
        let layout = BarLayout::compute(&self.cfg, self.last_width, &model);
        let blur_key = (self.last_width, layout.center_island.is_some());
        if self.last_blur_layout != Some(blur_key) {
            self.last_blur_layout = Some(blur_key);
            let rects = match self.cfg.style {
                BarStyle::Islands => {
                    let mut v = vec![layout.left_island, layout.right_island];
                    if let Some(c) = layout.center_island {
                        v.push(c);
                    }
                    v
                }
                _ => vec![layout.container],
            };
            cmds.push(SurfaceCommand::SetBlurRegions(rects));
        }
        cmds.push(SurfaceCommand::Redraw);
    }

    fn tick_interval(&self) -> Option<Duration> {
        if self.dpms_asleep {
            Some(Duration::from_secs(2))
        } else {
            Some(Duration::from_secs(1))
        }
    }

    fn render(&mut self, slot: &mut ShmBufferSlot, width: u32, height: u32, _scale_120: u32) -> bool {
        let model = self.build_model(width as i32, height as i32);
        let cfg = self.cfg.clone();
        let theme = self.theme.clone();
        if let Some(new_hash) = render_bar_if_dirty(
            slot,
            &self.corners,
            &mut self.atlas,
            &cfg,
            &theme,
            &model,
            self.last_hash,
        ) {
            self.last_hash = Some(new_hash);
            true
        } else {
            false
        }
    }
}
