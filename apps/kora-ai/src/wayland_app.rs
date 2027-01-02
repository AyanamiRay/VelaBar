//! Live right-anchored `Overlay` Wayland drawer for `KoraAI` (`kai`), plus multimodal
//! `memfd` PNG base64 data-URI encoding, IPC privacy safeguards, and background SSE streaming.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kora_draw::canvas::{CornerMaskTable, UiGlyph};
use kora_draw::font_cache::MappedFontSet;
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_draw::Rect;
use kora_input::{InputAction, TextInput};
use kora_ipc::{BusMessage, IpcSubscription, KoraBusClient};
use kora_theme::palette::{KoraTheme, ThemeMode};
use kora_theme::paths::KoraPaths;
use kora_wl::{
    LayerAnchor, LayerKind, ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole,
    WaylandSurfaceApp,
};
use zeroize::Zeroize;

use crate::{
    parse_markdown_blocks, resolve_api_key, send_code_to_shell, stream_completion, AiConfig,
    AiDrawerState, AttachmentPreview, HistoryRecord, MarkdownBlock, ProviderKind,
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

struct SharedStreamState {
    reply: Mutex<String>,
    dirty: AtomicBool,
    streaming: AtomicBool,
    finished_prompt: Mutex<Option<(String, String, String)>>,
}

/// Live right-anchored `Overlay` Wayland drawer for `KoraAI`.
pub struct KoraAiWaylandApp {
    paths: KoraPaths,
    pub cfg: AiConfig,
    pub drawer: AiDrawerState,
    input: TextInput,
    reply_markdown: String,
    cancel_flag: Arc<AtomicBool>,
    stream_state: Arc<SharedStreamState>,
    atlas: GlyphAtlas,
    corners: CornerMaskTable,
    theme: KoraTheme,
    bus: KoraBusClient,
    bus_sub: Option<IpcSubscription>,
    last_sub_attempt: Instant,
    logical_height: u32,
}

impl KoraAiWaylandApp {
    pub fn new(paths: &KoraPaths, cfg: AiConfig, initial_context: Option<String>) -> Self {
        let fonts = MappedFontSet::load_or_discover(&paths.font_cache_file(), "Inter");
        let mut drawer = AiDrawerState::new(cfg.incognito_default);
        drawer.open_wayland();
        if let Some(ctx) = initial_context {
            drawer.attachment = Some(AttachmentPreview::prepare(
                "context",
                &ctx,
                cfg.should_redact_ips(),
            ));
        }
        let bus = KoraBusClient::new(paths.bus_socket(), "kora-ai");
        let mut theme = KoraTheme::for_mode(ThemeMode::Dark);
        let bus_sub = match bus.subscribe_nonblocking() {
            Ok((sub, snap)) => {
                if let BusMessage::StateSnapshot {
                    theme: mode,
                    screencast_active,
                    ..
                } = snap.message
                {
                    theme = KoraTheme::for_mode(mode);
                    if screencast_active {
                        drawer.on_screencast_active(true);
                    }
                }
                Some(sub)
            }
            Err(_) => None,
        };
        Self {
            paths: paths.clone(),
            cfg,
            drawer,
            input: TextInput::new(),
            reply_markdown: String::new(),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            stream_state: Arc::new(SharedStreamState {
                reply: Mutex::new(String::new()),
                dirty: AtomicBool::new(false),
                streaming: AtomicBool::new(false),
                finished_prompt: Mutex::new(None),
            }),
            atlas: GlyphAtlas::new(fonts),
            corners: CornerMaskTable::new(),
            theme,
            bus,
            bus_sub,
            last_sub_attempt: Instant::now(),
            logical_height: 720,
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

    fn update_ime_rect(&self, cmds: &mut Vec<SurfaceCommand>) {
        let input_y = (self.logical_height as i32 - 60).max(120);
        cmds.push(SurfaceCommand::SetImeCursorRect(
            self.input.cursor_rect(26, input_y + 10, 9, 22),
        ));
    }

    fn start_streaming_prompt(&mut self, raw_prompt: &str) {
        // Cancel any previous in-flight request before launching the new one
        self.cancel_flag.store(true, Ordering::SeqCst);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Arc::clone(&cancel);

        let prompt_att =
            AttachmentPreview::prepare("drawer", raw_prompt, self.cfg.should_redact_ips());
        let mut combined_prompt = String::new();
        let mut total_redacted = prompt_att.redacted.count;
        if let Some(att) = &self.drawer.attachment {
            total_redacted += att.redacted.count;
            if !att.redacted.redacted_text.trim().is_empty() {
                combined_prompt.push_str("Context (");
                combined_prompt.push_str(&att.source);
                combined_prompt.push_str("):\n");
                combined_prompt.push_str(&att.redacted.redacted_text);
                combined_prompt.push_str("\n\nQuestion:\n");
            }
        }
        combined_prompt.push_str(&prompt_att.redacted.redacted_text);

        let (routed_ep, routed_model) = route_endpoint_for_prompt(&self.cfg, &combined_prompt);
        let mut routed_cfg = self.cfg.clone();
        if routed_ep == self.cfg.ollama_fallback_endpoint && routed_ep != self.cfg.endpoint {
            routed_cfg.provider = ProviderKind::OpenAiCompatible;
        }
        routed_cfg.endpoint = routed_ep.to_string();
        routed_cfg.model = routed_model.to_string();

        let api_key = resolve_api_key(&self.paths, &routed_cfg);
        let state = Arc::clone(&self.stream_state);
        if let Ok(mut g) = state.reply.lock() {
            g.clear();
            if total_redacted > 0 {
                g.push_str(&format!(
                    "[Privacy Guard: redacted {total_redacted} sensitive item(s)]\n\n"
                ));
            }
            self.reply_markdown.clone_from(&g);
        }
        state.streaming.store(true, Ordering::SeqCst);
        state.dirty.store(true, Ordering::SeqCst);

        let _ = thread::Builder::new()
            .name("kora-ai-stream".into())
            .spawn(move || {
                let res = stream_completion(
                    &routed_cfg,
                    api_key.as_deref().map(String::as_str),
                    &combined_prompt,
                    &cancel,
                    |delta| {
                        if let Ok(mut g) = state.reply.lock() {
                            g.push_str(delta);
                        }
                        state.dirty.store(true, Ordering::SeqCst);
                    },
                );
                match res {
                    Ok(full_reply) => {
                        if !cancel.load(Ordering::SeqCst) && !full_reply.is_empty() {
                            if let Ok(mut fin) = state.finished_prompt.lock() {
                                *fin = Some((combined_prompt, full_reply, routed_cfg.model));
                            }
                        }
                    }
                    Err(err) => {
                        if !cancel.load(Ordering::SeqCst) {
                            if let Ok(mut g) = state.reply.lock() {
                                // Plain text error banner (no triple-backtick code block so :send never executes errors!)
                                g.push_str(&format!(
                                    "Endpoint unreachable ({}): {}\nConfigure ~/.config/kora/ai.toml or start local Ollama.",
                                    routed_cfg.endpoint, err
                                ));
                            }
                            state.dirty.store(true, Ordering::SeqCst);
                        }
                    }
                }
                state.streaming.store(false, Ordering::SeqCst);
                state.dirty.store(true, Ordering::SeqCst);
            });
    }

    fn poll_ipc(&mut self, now: Instant, cmds: &mut Vec<SurfaceCommand>) {
        if self.bus_sub.is_none()
            && now.saturating_duration_since(self.last_sub_attempt) >= Duration::from_secs(2)
        {
            self.last_sub_attempt = now;
            if let Ok((sub, snap)) = self.bus.subscribe_nonblocking() {
                if let BusMessage::StateSnapshot {
                    theme: mode,
                    screencast_active,
                    ..
                } = snap.message
                {
                    self.theme = KoraTheme::for_mode(mode);
                    if screencast_active {
                        self.cancel_flag.store(true, Ordering::SeqCst);
                        self.drawer.on_screencast_active(true);
                        cmds.push(SurfaceCommand::HideAndReleaseShm);
                        cmds.push(SurfaceCommand::Exit);
                        return;
                    }
                    cmds.push(SurfaceCommand::Redraw);
                }
                self.bus_sub = Some(sub);
            }
        }
        let Some(sub) = &mut self.bus_sub else {
            return;
        };
        let envelopes = sub.poll_messages();
        if sub.is_disconnected() {
            self.bus_sub = None;
        }
        for env in envelopes {
            match env.message {
                BusMessage::ScreencastState { active: true, .. } => {
                    self.cancel_flag.store(true, Ordering::SeqCst);
                    self.drawer.on_screencast_active(true);
                    cmds.push(SurfaceCommand::HideAndReleaseShm);
                    cmds.push(SurfaceCommand::Exit);
                    return;
                }
                BusMessage::VaultLockAll { .. } => {
                    self.cancel_flag.store(true, Ordering::SeqCst);
                    self.drawer.on_vault_lock_all();
                    if let Ok(mut g) = self.stream_state.reply.lock() {
                        g.zeroize();
                        g.clear();
                    }
                    self.reply_markdown.zeroize();
                    self.reply_markdown.clear();
                    self.input.scrub();
                    cmds.push(SurfaceCommand::HideAndReleaseShm);
                    cmds.push(SurfaceCommand::Exit);
                    return;
                }
                BusMessage::AppearanceSync { theme, .. }
                | BusMessage::StateSnapshot { theme, .. } => {
                    self.theme = KoraTheme::for_mode(theme);
                    cmds.push(SurfaceCommand::Redraw);
                }
                BusMessage::AiPromptWithContext {
                    prompt,
                    context,
                    source,
                    image_token,
                    ..
                } => {
                    let mut att =
                        AttachmentPreview::prepare(source, &context, self.cfg.should_redact_ips());
                    att.image_memfd_label = image_token;
                    self.drawer.attachment = Some(att);
                    if !prompt.trim().is_empty() {
                        self.start_streaming_prompt(prompt.trim());
                    }
                    cmds.push(SurfaceCommand::Redraw);
                }
                _ => {}
            }
        }
    }
}

impl WaylandSurfaceApp for KoraAiWaylandApp {
    fn on_event(&mut self, ev: SurfaceEvent, cmds: &mut Vec<SurfaceCommand>) {
        if !self.drawer.visible {
            cmds.push(SurfaceCommand::HideAndReleaseShm);
            cmds.push(SurfaceCommand::Exit);
            return;
        }
        match ev {
            SurfaceEvent::Configured { height, .. } => {
                if height > 0 {
                    self.logical_height = height;
                }
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::Key { event, .. } => match self.input.handle_key(event) {
                InputAction::Cancel => {
                    if self.stream_state.streaming.load(Ordering::SeqCst) {
                        self.cancel_flag.store(true, Ordering::SeqCst);
                        cmds.push(SurfaceCommand::Redraw);
                    } else {
                        self.cancel_flag.store(true, Ordering::SeqCst);
                        self.drawer.hide();
                        cmds.push(SurfaceCommand::HideAndReleaseShm);
                        cmds.push(SurfaceCommand::Exit);
                    }
                }
                InputAction::Submit => {
                    let prompt = self.input.text().trim().to_string();
                    if prompt.is_empty() {
                        return;
                    }
                    if prompt == ":clear" {
                        self.drawer.attachment = None;
                        self.input.scrub();
                        cmds.push(SurfaceCommand::Redraw);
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
                    self.input.scrub();
                    self.start_streaming_prompt(&prompt);
                    cmds.push(SurfaceCommand::Redraw);
                }
                InputAction::Changed => {
                    self.update_ime_rect(cmds);
                    cmds.push(SurfaceCommand::Redraw);
                }
                _ => {}
            },
            SurfaceEvent::ImePreedit {
                text,
                cursor_begin,
                cursor_end,
            } => {
                self.input.set_preedit(text, cursor_begin, cursor_end);
                self.update_ime_rect(cmds);
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::ImeCommit { text } => {
                self.input.commit_str(&text);
                self.update_ime_rect(cmds);
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::CloseRequested => {
                self.cancel_flag.store(true, Ordering::SeqCst);
                self.drawer.hide();
                cmds.push(SurfaceCommand::HideAndReleaseShm);
                cmds.push(SurfaceCommand::Exit);
            }
            _ => {}
        }
    }

    fn on_tick(&mut self, now: Instant, cmds: &mut Vec<SurfaceCommand>) {
        self.poll_ipc(now, cmds);
        if self.stream_state.dirty.swap(false, Ordering::SeqCst) {
            if let Ok(g) = self.stream_state.reply.lock() {
                self.reply_markdown.clone_from(&g);
            }
            cmds.push(SurfaceCommand::Redraw);
        }
        if let Ok(mut fin) = self.stream_state.finished_prompt.lock() {
            if let Some((prompt, reply, model)) = fin.take() {
                let _ = self.drawer.append_history(
                    &self.paths.ai_history_file(),
                    HistoryRecord {
                        prompt,
                        reply,
                        model,
                    },
                );
            }
        }
    }

    fn tick_interval(&self) -> Option<Duration> {
        if self.stream_state.streaming.load(Ordering::Relaxed) {
            Some(Duration::from_millis(32))
        } else {
            Some(Duration::from_millis(250))
        }
    }

    fn render(&mut self, slot: &mut ShmBufferSlot, width: u32, height: u32, scale_120: u32) -> bool {
        slot.ensure_size(width, height);
        let s = (scale_120.max(60) as f32) / 120.0;
        let sc = |v: i32| ((v as f32) * s).round() as i32;
        let (w, h) = (width as i32, height as i32);
        let mut canvas = slot.canvas(&self.corners);
        canvas.clear_rect(Rect::new(0, 0, w, h), [0, 0, 0, 0]);
        canvas.draw_elevated_pill(
            Rect::new(0, 0, w, h),
            sc(12),
            self.theme.popup_bg,
            Some(self.theme.specular_top),
            Some(self.theme.border),
        );

        canvas.draw_ui_glyph(
            UiGlyph::SparkleAi,
            Rect::new(sc(16), sc(16), sc(22), sc(22)),
            self.theme.accent_start,
        );
        let streaming_tag = if self.stream_state.streaming.load(Ordering::Relaxed) {
            " · streaming..."
        } else if self.drawer.incognito {
            " · incognito"
        } else {
            ""
        };
        canvas.draw_text_faded(
            &mut self.atlas,
            &format!("KoraAI · {}{}", self.cfg.model, streaming_tag),
            sc(46),
            sc(32),
            (w - sc(64)).max(40),
            15.0 * s,
            self.theme.text_primary,
        );

        let mut y = sc(58);
        if let Some(att) = &self.drawer.attachment {
            let pill_txt = format!(
                "Attached {} ({} redacted, :clear removes)",
                att.source, att.redacted.count
            );
            canvas.draw_elevated_pill(
                Rect::new(sc(16), y, (w - sc(32)).max(40), sc(28)),
                sc(8),
                self.theme.surface_2,
                None,
                Some(self.theme.accent_start),
            );
            canvas.draw_text_faded(
                &mut self.atlas,
                &pill_txt,
                sc(26),
                y + sc(19),
                (w - sc(52)).max(32),
                12.5 * s,
                self.theme.accent_start,
            );
            y += sc(38);
        }

        let input_y = (h - sc(60)).max(sc(120));
        let max_text_y = input_y - sc(16);
        let approx_cols = (((w - sc(36)).max(80) as f32) / (8.2 * s).max(4.0)) as usize;
        let wrap_cols = approx_cols.max(24);
        let line_step = sc(21).max(14);

        'outer: for raw_line in self.reply_markdown.lines() {
            if raw_line.is_empty() {
                if y + line_step > max_text_y {
                    break;
                }
                y += line_step;
                continue;
            }
            for wrapped in soft_wrap_line(raw_line, wrap_cols) {
                if y + line_step > max_text_y {
                    break 'outer;
                }
                canvas.draw_text_faded(
                    &mut self.atlas,
                    &wrapped,
                    sc(18),
                    y + sc(15),
                    (w - sc(36)).max(32),
                    13.5 * s,
                    self.theme.text_primary,
                );
                y += line_step;
            }
        }

        // Bottom input box
        canvas.draw_elevated_pill(
            Rect::new(sc(16), input_y, (w - sc(32)).max(40), sc(42)),
            sc(10),
            self.theme.surface_2,
            None,
            Some(self.theme.accent_start),
        );
        let disp = if self.input.is_empty() {
            "Ask KoraAI... (Esc aborts/closes, :send -> KoraShell)".to_string()
        } else {
            self.input.display_text()
        };
        canvas.draw_text_faded(
            &mut self.atlas,
            &disp,
            sc(26),
            input_y + sc(26),
            (w - sc(52)).max(32),
            14.0 * s,
            self.theme.text_primary,
        );
        slot.mark_damage(Rect::new(0, 0, w, h));
        true
    }
}

fn soft_wrap_line(line: &str, max_chars: usize) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= max_chars {
        return vec![line.to_string()];
    }
    chars
        .chunks(max_chars.max(8))
        .map(|chunk| chunk.iter().collect())
        .collect()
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
        let (ep_dbg, _) = route_endpoint_for_prompt(
            &cfg,
            "debug why tokio mutex deadlocked across 3 tasks in rust",
        );
        assert!(ep_dbg.contains("deepseek"));
    }
}
