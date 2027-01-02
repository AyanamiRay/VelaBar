//! Live right-anchored `Overlay` Wayland drawer for `KoraAI` (`kai`), plus multimodal
//! `memfd` PNG base64 data-URI encoding and automatic local/cloud model routing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kora_draw::canvas::{CornerMaskTable, UiGlyph};
use kora_draw::font_cache::MappedFontSet;
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_draw::Rect;
use kora_input::{InputAction, TextInput};
use kora_ipc::KoraBusClient;
use kora_theme::palette::{KoraTheme, ThemeMode};
use kora_theme::paths::KoraPaths;
use kora_wl::{
    LayerAnchor, LayerKind, ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole,
    WaylandSurfaceApp,
};

use crate::{
    parse_markdown_blocks, send_code_to_shell, AiConfig, AiDrawerState, AttachmentPreview,
    MarkdownBlock,
};

/// Automatically route lightweight tasks (translation, short polish) to local Ollama
/// when configured, reserving cloud models for complex reasoning / debugging.
#[must_use]
pub fn route_endpoint_for_prompt<'a>(cfg: &'a AiConfig, prompt: &str) -> (&'a str, &'a str) {
    let lower = prompt.to_ascii_lowercase();
    let is_lightweight = prompt.len() < 160
        && (lower.starts_with("translate")
            || lower.starts_with("翻译")
            || lower.starts_with("polish")
            || lower.starts_with("润色"));
    if is_lightweight && !cfg.ollama_fallback_endpoint.is_empty() {
        (&cfg.ollama_fallback_endpoint, &cfg.ollama_fallback_model)
    } else {
        (&cfg.endpoint, &cfg.model)
    }
}

/// Encode raw PNG bytes (e.g. read from a `KoraShot` sealed `memfd`) into a standard
/// `data:image/png;base64,...` vision payload URI without writing to disk.
#[must_use]
pub fn encode_png_data_uri(png_bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(22 + (png_bytes.len() * 4).div_ceil(3));
    out.push_str("data:image/png;base64,");
    for chunk in png_bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Live right-anchored `Overlay` Wayland drawer for `KoraAI`.
pub struct KoraAiWaylandApp {
    pub cfg: AiConfig,
    pub drawer: AiDrawerState,
    input: TextInput,
    reply_markdown: String,
    cancel_flag: Arc<AtomicBool>,
    atlas: GlyphAtlas,
    corners: CornerMaskTable,
    theme: KoraTheme,
    bus: KoraBusClient,
}

impl KoraAiWaylandApp {
    pub fn new(paths: &KoraPaths, cfg: AiConfig, initial_context: Option<String>) -> Self {
        let fonts = MappedFontSet::load_or_discover(&paths.font_cache_file(), "Inter");
        let mut drawer = AiDrawerState::new(cfg.incognito_default);
        drawer.open();
        if let Some(ctx) = initial_context {
            drawer.attachment = Some(AttachmentPreview::prepare(
                "context",
                &ctx,
                !cfg.is_local_endpoint(),
            ));
        }
        Self {
            cfg,
            drawer,
            input: TextInput::new(),
            reply_markdown: String::new(),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            atlas: GlyphAtlas::new(fonts),
            corners: CornerMaskTable::new(),
            theme: KoraTheme::for_mode(ThemeMode::Dark),
            bus: KoraBusClient::new(paths.bus_socket(), "kora-ai"),
        }
    }

    #[must_use]
    pub fn surface_role() -> SurfaceRole {
        SurfaceRole::Layer {
            namespace: "kora-ai".into(),
            layer: LayerKind::Overlay,
            anchor: LayerAnchor::RIGHT_DRAWER,
            width: 440,
            height: 0,
            exclusive_zone: 0,
            exclusive_keyboard: true,
            click_through: false,
            request_blur: true,
        }
    }
}

impl WaylandSurfaceApp for KoraAiWaylandApp {
    fn on_event(&mut self, ev: SurfaceEvent, cmds: &mut Vec<SurfaceCommand>) {
        match ev {
            SurfaceEvent::Key { event, .. } => match self.input.handle_key(event) {
                InputAction::Cancel => {
                    self.cancel_flag.store(true, Ordering::SeqCst);
                    self.drawer.hide();
                    cmds.push(SurfaceCommand::HideAndReleaseShm);
                    cmds.push(SurfaceCommand::Exit);
                }
                InputAction::Submit => {
                    let prompt = self.input.text().trim().to_string();
                    if prompt.is_empty() {
                        return;
                    }
                    // If user typed `:send` and reply has a code block, send safely to KoraShell
                    if prompt == ":send" {
                        for b in parse_markdown_blocks(&self.reply_markdown) {
                            if let MarkdownBlock::CodeBlock { code, .. } = b {
                                let _ = send_code_to_shell(&self.bus, &code, None);
                                break;
                            }
                        }
                        self.input.scrub();
                        cmds.push(SurfaceCommand::Redraw);
                        return;
                    }
                    let att = AttachmentPreview::prepare("drawer", &prompt, !self.cfg.is_local_endpoint());
                    self.reply_markdown = format!(
                        "Prepared redacted prompt ({} items redacted) for model `{}`:\n```text\n{}\n```",
                        att.redacted.count, self.cfg.model, att.redacted.redacted_text
                    );
                    self.input.scrub();
                    cmds.push(SurfaceCommand::Redraw);
                }
                InputAction::Changed => {
                    cmds.push(SurfaceCommand::SetImeCursorRect(
                        self.input.cursor_rect(24, 620, 9, 22),
                    ));
                    cmds.push(SurfaceCommand::Redraw);
                }
                _ => {}
            },
            SurfaceEvent::ImeCommit { text } => {
                self.input.commit_str(&text);
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::CloseRequested => {
                self.drawer.hide();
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
        let (w, h) = (width as i32, height as i32);
        let mut canvas = slot.canvas(&self.corners);
        canvas.clear_rect(Rect::new(0, 0, w, h), [0, 0, 0, 0]);
        canvas.draw_elevated_pill(
            Rect::new(0, 0, w, h),
            12,
            self.theme.popup_bg,
            Some(self.theme.specular_top),
            Some(self.theme.border),
        );

        canvas.draw_ui_glyph(UiGlyph::SparkleAi, Rect::new(16, 16, 22, 22), self.theme.accent_start);
        canvas.draw_text_faded(
            &mut self.atlas,
            &format!("KoraAI · {}", self.cfg.model),
            46,
            32,
            w - 64,
            15.0,
            self.theme.text_primary,
        );

        let mut y = 58;
        if let Some(att) = &self.drawer.attachment {
            let pill_txt = format!(
                "Attached {} ({} secrets redacted)",
                att.source, att.redacted.count
            );
            canvas.draw_elevated_pill(
                Rect::new(16, y, w - 32, 28),
                8,
                self.theme.surface_2,
                None,
                Some(self.theme.accent_start),
            );
            canvas.draw_text_faded(
                &mut self.atlas,
                &pill_txt,
                26,
                y + 19,
                w - 52,
                12.5,
                self.theme.accent_start,
            );
            y += 38;
        }

        for line in self.reply_markdown.lines().take(24) {
            canvas.draw_text_faded(
                &mut self.atlas,
                line,
                18,
                y + 16,
                w - 36,
                13.5,
                self.theme.text_primary,
            );
            y += 22;
        }

        // Bottom input box
        let input_y = (h - 60).max(120);
        canvas.draw_elevated_pill(
            Rect::new(16, input_y, w - 32, 42),
            10,
            self.theme.surface_2,
            None,
            Some(self.theme.accent_start),
        );
        let disp = if self.input.is_empty() {
            "Ask KoraAI... (Esc closes, :send fills KoraShell)".to_string()
        } else {
            self.input.display_text()
        };
        canvas.draw_text_faded(
            &mut self.atlas,
            &disp,
            26,
            input_y + 26,
            w - 52,
            14.0,
            self.theme.text_primary,
        );
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multimodal_png_data_uri_and_smart_local_routing_work() {
        let uri = encode_png_data_uri(b"\x89PNG");
        assert!(uri.starts_with("data:image/png;base64,"));

        let cfg = AiConfig {
            endpoint: "https://api.deepseek.com/v1/chat/completions".into(),
            model: "deepseek-chat".into(),
            ..AiConfig::default()
        };
        let (ep_tr, _) = route_endpoint_for_prompt(&cfg, "translate hello world");
        assert!(ep_tr.contains("127.0.0.1"));
        let (ep_dbg, _) = route_endpoint_for_prompt(&cfg, "debug why tokio mutex deadlocked across 3 tasks in rust");
        assert!(ep_dbg.contains("deepseek"));
    }
}
