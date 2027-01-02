//! Live Wayland `Overlay` launcher GUI for `KoraLaunch` (`klaunch`).
//! Supports ALL 7 modes (`Apps`, `@SshHost`, `:Clipboard`, `/Windows`, `=Calculator`,
//! `?QuickAi`, `>PowerSession`) with `kora-input`, `zwp_text_input_v3` IME cursor rect,
//! `nucleo` + Pinyin, `xdg_activation_v1`, and `0 SHM` release on hide/exit.

use std::time::Duration;

use kora_draw::canvas::{CornerMaskTable, UiGlyph};
use kora_draw::font_cache::MappedFontSet;
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_draw::Rect;
use kora_input::{InputAction, TextInput};
use kora_ipc::{BusMessage, KoraBusClient};
use kora_osd::{DisplayMode, OsdController, SessionAction};
use kora_ssh::{HostCatalog, HostEntry};
use kora_theme::palette::{KoraTheme, ThemeMode};
use kora_theme::paths::KoraPaths;
use kora_wl::{
    LayerAnchor, LayerKind, ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole,
    WaylandSurfaceApp, WindowEntry,
};

use crate::{
    eval_calc, launch_detached, parse_query_mode, rank_apps, scan_desktop_entries, DesktopApp,
    LauncherMode,
};

const MAX_VISIBLE_ROWS: usize = 7;

const POWER_ITEMS: &[(&str, &str)] = &[
    ("Lock Screen", "lock"),
    ("Suspend", "suspend"),
    ("Log Out", "logout"),
    ("Reboot", "reboot"),
    ("Shut Down", "shutdown"),
    ("Display: Extend", "display-extend"),
    ("Display: Mirror", "display-mirror"),
];

pub struct KoraLaunchWaylandApp {
    input: TextInput,
    apps: Vec<DesktopApp>,
    hosts: Vec<HostEntry>,
    windows: Vec<WindowEntry>,
    selected_idx: usize,
    atlas: GlyphAtlas,
    corners: CornerMaskTable,
    theme: KoraTheme,
    bus: KoraBusClient,
    last_serial: u32,
}

impl KoraLaunchWaylandApp {
    pub fn new(paths: &KoraPaths, initial_prefix: &str) -> Self {
        let fonts = MappedFontSet::load_or_discover(&paths.font_cache_file(), "Inter");
        let mut input = TextInput::new();
        if !initial_prefix.is_empty() {
            input.set_text(initial_prefix);
        }
        let catalog = HostCatalog::load_or_default(&paths.hosts_config());
        let theme = KoraTheme::resolve("kora-dark", &paths.themes_dir(), false, 95, false);
        Self {
            input,
            apps: scan_desktop_entries(&[]),
            hosts: catalog.hosts,
            windows: Vec::new(),
            selected_idx: 0,
            atlas: GlyphAtlas::new(fonts),
            corners: CornerMaskTable::new(),
            theme: if theme.name.is_empty() {
                KoraTheme::for_mode(ThemeMode::Dark)
            } else {
                theme
            },
            bus: KoraBusClient::new(paths.bus_socket(), "kora-launch"),
            last_serial: 0,
        }
    }

    #[must_use]
    pub fn surface_role() -> SurfaceRole {
        SurfaceRole::Layer {
            namespace: "kora-launch".into(),
            layer: LayerKind::Overlay,
            anchor: LayerAnchor::CENTERED,
            width: 620,
            height: 420,
            exclusive_zone: 0,
            exclusive_keyboard: true,
            click_through: false,
            request_blur: true,
        }
    }

    fn current_item_count(&self) -> usize {
        let (mode, rest) = parse_query_mode(self.input.text());
        let q = rest.to_ascii_lowercase();
        let raw = match mode {
            LauncherMode::Apps => rank_apps(&self.apps, rest).len(),
            LauncherMode::SshHost => self
                .hosts
                .iter()
                .filter(|h| q.is_empty() || h.name.to_ascii_lowercase().contains(&q) || h.address.contains(&q))
                .count(),
            LauncherMode::Windows => self
                .windows
                .iter()
                .filter(|w| q.is_empty() || w.title.to_ascii_lowercase().contains(&q) || w.app_id.to_ascii_lowercase().contains(&q))
                .count(),
            LauncherMode::PowerSession => POWER_ITEMS
                .iter()
                .filter(|(label, _)| q.is_empty() || label.to_ascii_lowercase().contains(&q))
                .count(),
            LauncherMode::Calculator | LauncherMode::QuickAi | LauncherMode::Clipboard => 1,
        };
        raw.min(MAX_VISIBLE_ROWS)
    }

    fn clamp_selection(&mut self) {
        let max_idx = self.current_item_count().saturating_sub(1);
        self.selected_idx = self.selected_idx.min(max_idx);
    }

    fn execute_selection(&self, cmds: &mut Vec<SurfaceCommand>) {
        let (mode, rest) = parse_query_mode(self.input.text());
        let q = rest.to_ascii_lowercase();
        match mode {
            LauncherMode::Calculator => {
                if let Ok(res) = eval_calc(rest) {
                    let _ = self.bus.send(BusMessage::ClipboardPush {
                        mime: "text/plain".into(),
                        label: "calc".into(),
                        payload_b64: res.formatted,
                    });
                }
            }
            LauncherMode::QuickAi => {
                let rep = kora_redact::redact(rest, true);
                let _ = self.bus.send(BusMessage::AiPromptWithContext {
                    prompt: rep.redacted_text.clone(),
                    context: String::new(),
                    source: "kora-launch".into(),
                    redacted_count: rep.count,
                    image_token: None,
                });
                let _ = launch_detached(&format!("kora-ai drawer --context \"{}\"", rep.redacted_text.replace('"', "'")));
            }
            LauncherMode::SshHost => {
                let filtered: Vec<&HostEntry> = self
                    .hosts
                    .iter()
                    .filter(|h| q.is_empty() || h.name.to_ascii_lowercase().contains(&q) || h.address.contains(&q))
                    .take(MAX_VISIBLE_ROWS)
                    .collect();
                let target_host = filtered
                    .get(self.selected_idx)
                    .map(|h| h.name.clone())
                    .unwrap_or_else(|| rest.to_string());
                if !target_host.is_empty() {
                    let _ = self.bus.send(BusMessage::OpenHost {
                        host: target_host.clone(),
                        new_window: true,
                    });
                    let _ = launch_detached(&format!("kora-shell ssh {target_host}"));
                }
            }
            LauncherMode::Windows => {
                let filtered: Vec<&WindowEntry> = self
                    .windows
                    .iter()
                    .filter(|w| q.is_empty() || w.title.to_ascii_lowercase().contains(&q) || w.app_id.to_ascii_lowercase().contains(&q))
                    .take(MAX_VISIBLE_ROWS)
                    .collect();
                if let Some(win) = filtered.get(self.selected_idx) {
                    cmds.push(SurfaceCommand::ActivateWindow(win.uuid.clone()));
                }
            }
            LauncherMode::Clipboard => {
                if !rest.is_empty() {
                    let _ = self.bus.send(BusMessage::ClipboardPush {
                        mime: "text/plain".into(),
                        label: "launcher".into(),
                        payload_b64: rest.to_string(),
                    });
                }
            }
            LauncherMode::PowerSession => {
                let filtered: Vec<&(&str, &str)> = POWER_ITEMS
                    .iter()
                    .filter(|(label, _)| q.is_empty() || label.to_ascii_lowercase().contains(&q))
                    .take(MAX_VISIBLE_ROWS)
                    .collect();
                if let Some((_, code)) = filtered.get(self.selected_idx) {
                    let (prog, args) = match *code {
                        "suspend" => OsdController::session_action_command(SessionAction::Suspend),
                        "logout" => OsdController::session_action_command(SessionAction::Logout),
                        "reboot" => OsdController::session_action_command(SessionAction::Reboot),
                        "shutdown" => OsdController::session_action_command(SessionAction::Shutdown),
                        "display-extend" => OsdController::display_switch_command(DisplayMode::Extend),
                        "display-mirror" => OsdController::display_switch_command(DisplayMode::Mirror),
                        _ => OsdController::session_action_command(SessionAction::Lock),
                    };
                    let cmdline = std::iter::once(prog)
                        .chain(args.iter().copied())
                        .collect::<Vec<_>>()
                        .join(" ");
                    let _ = launch_detached(&cmdline);
                }
            }
            LauncherMode::Apps => {
                let ranked = rank_apps(&self.apps, rest);
                if let Some(app) = ranked.get(self.selected_idx) {
                    if self.last_serial != 0 {
                        cmds.push(SurfaceCommand::RequestActivation {
                            app_id: app.id.clone(),
                            serial: self.last_serial,
                        });
                    }
                    let _ = launch_detached(&app.exec);
                }
            }
        }
        cmds.push(SurfaceCommand::HideAndReleaseShm);
        cmds.push(SurfaceCommand::Exit);
    }
}

impl WaylandSurfaceApp for KoraLaunchWaylandApp {
    fn on_event(&mut self, ev: SurfaceEvent, cmds: &mut Vec<SurfaceCommand>) {
        match ev {
            SurfaceEvent::WindowsChanged(list) => {
                self.windows = list;
                self.clamp_selection();
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::Key { event, serial, .. } => {
                self.last_serial = serial;
                match self.input.handle_key(event) {
                    InputAction::Cancel => {
                        cmds.push(SurfaceCommand::HideAndReleaseShm);
                        cmds.push(SurfaceCommand::Exit);
                    }
                    InputAction::Submit => self.execute_selection(cmds),
                    InputAction::SelectNext => {
                        let max_idx = self.current_item_count().saturating_sub(1);
                        self.selected_idx = self.selected_idx.saturating_add(1).min(max_idx);
                        cmds.push(SurfaceCommand::Redraw);
                    }
                    InputAction::SelectPrev => {
                        self.selected_idx = self.selected_idx.saturating_sub(1);
                        cmds.push(SurfaceCommand::Redraw);
                    }
                    InputAction::Changed => {
                        self.selected_idx = 0;
                        cmds.push(SurfaceCommand::SetImeCursorRect(
                            self.input.cursor_rect(48, 22, 9, 24),
                        ));
                        cmds.push(SurfaceCommand::Redraw);
                    }
                    _ => {}
                }
            }
            SurfaceEvent::ImePreedit {
                text,
                cursor_begin,
                cursor_end,
            } => {
                self.input.set_preedit(text, cursor_begin, cursor_end);
                cmds.push(SurfaceCommand::SetImeCursorRect(
                    self.input.cursor_rect(48, 22, 9, 24),
                ));
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::ImeCommit { text } => {
                self.input.commit_str(&text);
                self.selected_idx = 0;
                cmds.push(SurfaceCommand::SetImeCursorRect(
                    self.input.cursor_rect(48, 22, 9, 24),
                ));
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::CloseRequested => {
                cmds.push(SurfaceCommand::HideAndReleaseShm);
                cmds.push(SurfaceCommand::Exit);
            }
            _ => {}
        }
    }

    fn tick_interval(&self) -> Option<Duration> {
        None
    }

    fn render(&mut self, slot: &mut ShmBufferSlot, width: u32, height: u32, _scale_120: u32) -> bool {
        slot.ensure_size(width, height);
        let w = width as i32;
        let h = height as i32;
        let mut canvas = slot.canvas(&self.corners);
        canvas.clear_rect(Rect::new(0, 0, w, h), [0, 0, 0, 0]);
        canvas.draw_elevated_pill(
            Rect::new(0, 0, w, h),
            14,
            self.theme.popup_bg,
            Some(self.theme.specular_top),
            Some(self.theme.border),
        );

        canvas.draw_elevated_pill(
            Rect::new(16, 16, w - 32, 44),
            10,
            self.theme.surface_2,
            None,
            Some(self.theme.accent_start),
        );
        canvas.draw_ui_glyph(UiGlyph::KoraMark, Rect::new(22, 26, 24, 24), self.theme.accent_start);
        let shown = if self.input.is_empty() {
            "Search apps, @host, :clip, /win, =calc, ?ai, >power...".to_string()
        } else {
            self.input.display_text()
        };
        let text_col = if self.input.is_empty() {
            self.theme.text_muted
        } else {
            self.theme.text_primary
        };
        canvas.draw_text_faded(&mut self.atlas, &shown, 52, 44, w - 76, 16.0, text_col);

        let (mode, rest) = parse_query_mode(self.input.text());
        let q = rest.to_ascii_lowercase();
        let mut y = 74;

        match mode {
            LauncherMode::Calculator => {
                let label = match eval_calc(rest) {
                    Ok(c) => format!("= {}  (hex: {:?}, bin: {:?})", c.formatted, c.hex, c.binary),
                    Err(_) => "Enter arithmetic expression (e.g. 0xFF + sqrt(16))".into(),
                };
                canvas.draw_text_faded(&mut self.atlas, &label, 24, y + 24, w - 48, 15.0, self.theme.accent_start);
            }
            LauncherMode::QuickAi => {
                let label = format!("Ask KoraAI (auto-redacted): {rest}");
                canvas.draw_text_faded(&mut self.atlas, &label, 24, y + 24, w - 48, 15.0, self.theme.accent_start);
            }
            LauncherMode::Clipboard => {
                let label = format!("Clipboard filter / push: {rest}");
                canvas.draw_text_faded(&mut self.atlas, &label, 24, y + 24, w - 48, 15.0, self.theme.text_primary);
            }
            LauncherMode::SshHost => {
                let rows: Vec<String> = self
                    .hosts
                    .iter()
                    .filter(|h| q.is_empty() || h.name.to_ascii_lowercase().contains(&q) || h.address.contains(&q))
                    .take(MAX_VISIBLE_ROWS)
                    .map(|h| format!("@{} — {}@{}:{}", h.name, h.user, h.address, h.port))
                    .collect();
                for (idx, row) in rows.iter().enumerate() {
                    if idx == self.selected_idx {
                        canvas.draw_elevated_pill(Rect::new(16, y, w - 32, 42), 8, self.theme.surface_active, None, None);
                    }
                    canvas.draw_text_faded(&mut self.atlas, row, 28, y + 26, w - 64, 14.5, self.theme.text_primary);
                    y += 46;
                }
            }
            LauncherMode::Windows => {
                let rows: Vec<String> = self
                    .windows
                    .iter()
                    .filter(|win| q.is_empty() || win.title.to_ascii_lowercase().contains(&q) || win.app_id.to_ascii_lowercase().contains(&q))
                    .take(MAX_VISIBLE_ROWS)
                    .map(|win| format!("[{}] {}", win.app_id, win.title))
                    .collect();
                for (idx, row) in rows.iter().enumerate() {
                    if idx == self.selected_idx {
                        canvas.draw_elevated_pill(Rect::new(16, y, w - 32, 42), 8, self.theme.surface_active, None, None);
                    }
                    canvas.draw_text_faded(&mut self.atlas, row, 28, y + 26, w - 64, 14.5, self.theme.text_primary);
                    y += 46;
                }
            }
            LauncherMode::PowerSession => {
                let rows: Vec<&str> = POWER_ITEMS
                    .iter()
                    .filter(|(label, _)| q.is_empty() || label.to_ascii_lowercase().contains(&q))
                    .take(MAX_VISIBLE_ROWS)
                    .map(|(label, _)| *label)
                    .collect();
                for (idx, row) in rows.iter().enumerate() {
                    if idx == self.selected_idx {
                        canvas.draw_elevated_pill(Rect::new(16, y, w - 32, 42), 8, self.theme.surface_active, None, None);
                    }
                    canvas.draw_text_faded(&mut self.atlas, row, 28, y + 26, w - 64, 14.5, self.theme.text_primary);
                    y += 46;
                }
            }
            LauncherMode::Apps => {
                let ranked = rank_apps(&self.apps, rest);
                for (idx, app) in ranked.iter().take(MAX_VISIBLE_ROWS).enumerate() {
                    if idx == self.selected_idx {
                        canvas.draw_elevated_pill(Rect::new(16, y, w - 32, 42), 8, self.theme.surface_active, None, None);
                    }
                    canvas.draw_text_faded(&mut self.atlas, &app.name, 28, y + 26, w - 64, 14.5, self.theme.text_primary);
                    y += 46;
                }
            }
        }
        true
    }
}
