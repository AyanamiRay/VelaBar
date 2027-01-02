//! Live Wayland `zwlr_layer_shell_v1` + KWin Blur + Workspace/Window event handler for `KoraBar`.

use std::time::{Duration, Instant};

use chrono::{Local, Timelike};
use kora_draw::canvas::CornerMaskTable;
use kora_draw::font_cache::MappedFontSet;
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_ipc::{BusMessage, KoraBusClient, KoraBusHub, OsdKind, ProgressState};
use kora_theme::lunar;
use kora_theme::palette::KoraTheme;
use kora_theme::paths::KoraPaths;
use kora_wl::{
    LayerAnchor, LayerKind, ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole,
    WaylandSurfaceApp, WindowEntry, WorkspaceEntry,
};

use crate::config::{BarConfig, BarEdge, BarStyle};
use crate::layout::{BarDisplayModel, BarLayout, ShellTaskIndicator};
use crate::render::render_bar_if_dirty;
use crate::telemetry::TelemetrySampler;

pub struct KoraBarWaylandApp {
    pub cfg: BarConfig,
    pub theme: KoraTheme,
    atlas: GlyphAtlas,
    corners: CornerMaskTable,
    sampler: TelemetrySampler,
    fallback_hub: Option<KoraBusHub>,
    _sni_watcher: Option<zbus::blocking::Connection>,
    session_dbus: Option<zbus::blocking::Connection>,
    bus_client: KoraBusClient,
    windows: Vec<WindowEntry>,
    workspaces: Vec<WorkspaceEntry>,
    mpris_title: Option<String>,
    mpris_tick_div: u8,
    shell_progress: Option<ShellTaskIndicator>,
    caffeine_active: bool,
    screencast_active: bool,
    volume_pct: u8,
    muted: bool,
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
        let sni_watcher = crate::services::try_claim_sni_watcher();
        let session_dbus = zbus::blocking::Connection::session().ok();
        let (volume_pct, muted) = crate::services::query_pipewire_volume().unwrap_or((65, false));
        let bus_client = KoraBusClient::new(paths.bus_socket(), "kora-bar");
        let theme = KoraTheme::resolve(
            &cfg.theme_name,
            &paths.themes_dir(),
            cfg.theme == kora_theme::palette::ThemeMode::Light,
            92,
            false,
        );

        Self {
            last_height: cfg.height_px as i32,
            cfg,
            theme,
            atlas: GlyphAtlas::new(fonts),
            corners: CornerMaskTable::new(),
            sampler: TelemetrySampler::new(),
            fallback_hub,
            _sni_watcher: sni_watcher,
            session_dbus,
            bus_client,
            windows: Vec::new(),
            workspaces: Vec::new(),
            mpris_title: None,
            mpris_tick_div: 0,
            shell_progress: None,
            caffeine_active: false,
            screencast_active: false,
            volume_pct,
            muted,
            last_hash: None,
            last_blur_layout: None,
            last_width: 1920,
            dpms_asleep: false,
        }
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

    fn build_model(&mut self, width: i32, height: i32) -> BarDisplayModel {
        let now = Local::now();
        let clock_label = format!("{:02}:{:02}", now.hour(), now.minute());
        let lunar_label = self
            .cfg
            .show_lunar
            .then(|| lunar::short_label(now.date_naive()).map(String::from))
            .flatten();
        let t = self.sampler.sample();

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
            widget_texts: Vec::new(),
        }
    }
}

impl WaylandSurfaceApp for KoraBarWaylandApp {
    fn on_event(&mut self, ev: SurfaceEvent, cmds: &mut Vec<SurfaceCommand>) {
        match ev {
            SurfaceEvent::Configured { width, height, .. } => {
                self.last_width = width as i32;
                self.last_height = height as i32;
                self.last_hash = None;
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
                // Left click on workspace pills switches active workspace
                if button == 272 {
                    let ws_idx = ((px - 18) / 28).max(0) as usize;
                    if let Some(ws) = self.workspaces.get(ws_idx) {
                        cmds.push(SurfaceCommand::ActivateWorkspace(ws.id.clone()));
                    } else if px > self.last_width - 42 {
                        // Right-most AI sparkle button -> trigger KoraAI
                        let _ = self.bus_client.send(BusMessage::LauncherOpen {
                            prefix: "?".into(),
                        });
                    }
                } else if button == 274 {
                    // Middle click toggles PipeWire audio mute + OSD
                    crate::services::toggle_pipewire_mute();
                    self.muted = !self.muted;
                    let _ = self.bus_client.send(BusMessage::OsdShow {
                        kind: OsdKind::Volume,
                        label: "Volume".into(),
                        value: self.volume_pct,
                        muted: self.muted,
                    });
                    cmds.push(SurfaceCommand::Redraw);
                } else if button == 273 {
                    // Right click toggles Caffeine idle inhibitor
                    self.caffeine_active = !self.caffeine_active;
                    cmds.push(SurfaceCommand::SetIdleInhibit(self.caffeine_active));
                    cmds.push(SurfaceCommand::Redraw);
                }
            }
            SurfaceEvent::PointerScroll { delta_y } => {
                if delta_y < 0.0 {
                    crate::services::adjust_pipewire_volume(5);
                    self.volume_pct = self.volume_pct.saturating_add(5).min(100);
                } else if delta_y > 0.0 {
                    crate::services::adjust_pipewire_volume(-5);
                    self.volume_pct = self.volume_pct.saturating_sub(5);
                }
                let _ = self.bus_client.send(BusMessage::OsdShow {
                    kind: OsdKind::Volume,
                    label: "Volume".into(),
                    value: self.volume_pct,
                    muted: self.muted,
                });
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::CloseRequested => cmds.push(SurfaceCommand::Exit),
            _ => {}
        }
    }

    fn on_tick(&mut self, _now: Instant, cmds: &mut Vec<SurfaceCommand>) {
        if let Some(hub) = &self.fallback_hub {
            let (msgs, stop) = hub.poll_once();
            if stop {
                cmds.push(SurfaceCommand::Exit);
                return;
            }
            for env in msgs {
                match env.message {
                    BusMessage::AppearanceSync {
                        theme,
                        accent_start,
                        accent_end,
                        ..
                    } => {
                        self.theme = KoraTheme::for_mode(theme);
                        self.theme.accent_start = accent_start;
                        self.theme.accent_end = accent_end;
                        self.last_hash = None;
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
                    _ => {}
                }
            }
        }
        if !self.dpms_asleep {
            // Reused D-Bus session connection polled at most every 3s (zero per-tick FD churn!)
            self.mpris_tick_div = self.mpris_tick_div.wrapping_add(1);
            if self.mpris_tick_div.is_multiple_of(3) {
                if let Some(conn) = &self.session_dbus {
                    self.mpris_title = crate::services::query_mpris_playing_title_on(conn);
                }
            }
            // Emit exact KWin multi-island blur regions whenever layout presence changes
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
    }

    fn tick_interval(&self) -> Option<Duration> {
        if self.dpms_asleep {
            None
        } else {
            Some(Duration::from_secs(1))
        }
    }

    fn render(&mut self, slot: &mut ShmBufferSlot, width: u32, height: u32, _scale_120: u32) -> bool {
        let model = self.build_model(width as i32, height as i32);
        let layout = BarLayout::compute(&self.cfg, width as i32, &model);
        let blur_key = (width as i32, layout.center_island.is_some());
        if self.last_blur_layout != Some(blur_key) {
            self.last_blur_layout = Some(blur_key);
        }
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
            // Note: blur rects for KWin are synced by caller when islands change
            let _ = match cfg.style {
                BarStyle::Islands => layout.center_island.is_some(),
                _ => true,
            };
            true
        } else {
            false
        }
    }
}
