//! Live Wayland `Overlay` launcher GUI for `KoraLaunch` (`klaunch`).
//! Uses `kora-input`, `zwp_text_input_v3` IME cursor rect, `nucleo` + Pinyin, `=calc`,
//! `?ai`, `@ssh`, `xdg_activation_v1`, and `0 SHM` release on hide/exit.

use std::time::Duration;

use kora_draw::canvas::{CornerMaskTable, UiGlyph};
use kora_draw::font_cache::MappedFontSet;
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_draw::Rect;
use kora_input::{InputAction, TextInput};
use kora_ipc::{BusMessage, KoraBusClient};
use kora_theme::palette::{KoraTheme, ThemeMode};
use kora_theme::paths::KoraPaths;
use kora_wl::{
    LayerAnchor, LayerKind, ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole,
    WaylandSurfaceApp,
};

use crate::{
    eval_calc, launch_detached, parse_query_mode, rank_apps, scan_desktop_entries, DesktopApp,
    LauncherMode,
};

pub struct KoraLaunchWaylandApp {
    input: TextInput,
    apps: Vec<DesktopApp>,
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
        Self {
            input,
            apps: scan_desktop_entries(&[]),
            selected_idx: 0,
            atlas: GlyphAtlas::new(fonts),
            corners: CornerMaskTable::new(),
            theme: KoraTheme::for_mode(ThemeMode::Dark),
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

    fn execute_selection(&self, cmds: &mut Vec<SurfaceCommand>) {
        let (mode, rest) = parse_query_mode(self.input.text());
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
                    prompt: rep.redacted_text,
                    context: String::new(),
                    source: "kora-launch".into(),
                    redacted_count: rep.count,
                    image_token: None,
                });
            }
            LauncherMode::SshHost => {
                let _ = self.bus.send(BusMessage::OpenHost {
                    host: rest.to_string(),
                    new_window: true,
                });
            }
            _ => {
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
            SurfaceEvent::Key { event, serial, .. } => {
                self.last_serial = serial;
                match self.input.handle_key(event) {
                    InputAction::Cancel => {
                        cmds.push(SurfaceCommand::HideAndReleaseShm);
                        cmds.push(SurfaceCommand::Exit);
                    }
                    InputAction::Submit => self.execute_selection(cmds),
                    InputAction::SelectNext => {
                        self.selected_idx = self.selected_idx.saturating_add(1).min(7);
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
        None // Pure event-driven 0 Hz idle!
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

        // Input box
        canvas.draw_elevated_pill(
            Rect::new(16, 16, w - 32, 44),
            10,
            self.theme.surface_2,
            None,
            Some(self.theme.accent_start),
        );
        canvas.draw_ui_glyph(UiGlyph::Search, Rect::new(24, 28, 20, 20), self.theme.accent_start);
        let shown = if self.input.is_empty() {
            "Search apps, @host, :clip, =calc, ?ai...".to_string()
        } else {
            self.input.display_text()
        };
        let text_col = if self.input.is_empty() {
            self.theme.text_muted
        } else {
            self.theme.text_primary
        };
        canvas.draw_text_faded(&mut self.atlas, &shown, 52, 44, w - 76, 16.0, text_col);

        // Results
        let (mode, rest) = parse_query_mode(self.input.text());
        let mut y = 74;
        match mode {
            LauncherMode::Calculator => {
                let label = match eval_calc(rest) {
                    Ok(c) => format!("= {}  (hex: {:?})", c.formatted, c.hex),
                    Err(_) => "Enter arithmetic expression (e.g. 0xFF + sqrt(16))".into(),
                };
                canvas.draw_text_faded(
                    &mut self.atlas,
                    &label,
                    24,
                    y + 24,
                    w - 48,
                    15.0,
                    self.theme.accent_start,
                );
            }
            LauncherMode::QuickAi => {
                let label = format!("Ask KoraAI (auto-redacted): {rest}");
                canvas.draw_text_faded(
                    &mut self.atlas,
                    &label,
                    24,
                    y + 24,
                    w - 48,
                    15.0,
                    self.theme.accent_start,
                );
            }
            _ => {
                let ranked = rank_apps(&self.apps, rest);
                for (idx, app) in ranked.iter().take(7).enumerate() {
                    let row_rect = Rect::new(16, y, w - 32, 42);
                    if idx == self.selected_idx {
                        canvas.draw_elevated_pill(
                            row_rect,
                            8,
                            self.theme.surface_active,
                            None,
                            None,
                        );
                    }
                    canvas.draw_text_faded(
                        &mut self.atlas,
                        &app.name,
                        28,
                        y + 26,
                        w - 64,
                        14.5,
                        self.theme.text_primary,
                    );
                    y += 46;
                }
            }
        }
        true
    }
}
