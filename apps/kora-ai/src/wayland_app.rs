//! Live right-anchored `Overlay` Wayland drawer for `KoraAI` (`kai`), featuring:
//! - Multi-turn conversation memory (up to 12 messages / 6 turns, `:reset` clears)
//! - Mouse-wheel scrolling for long Markdown replies
//! - `0 Hz` idle FD-driven IPC + SSE streaming wakeup via `calloop`
//! - Full 14-theme live sync, Screencast Safe-Guard auto-hide, and `VaultLockAll` RAM wipe.

use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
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
    parse_markdown_blocks, resolve_api_key, send_code_to_shell, stream_chat_completion, AiConfig,
    AiDrawerState, AttachmentPreview, ChatMessage, HistoryRecord, MarkdownBlock, ProviderKind,
};

const MAX_CONTEXT_MESSAGES: usize = 12;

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
    wake_tx: Mutex<Option<UnixStream>>,
}

impl SharedStreamState {
    fn notify_ui(&self) {
        if let Ok(mut g) = self.wake_tx.lock() {
            if let Some(tx) = g.as_mut() {
                let _ = tx.write_all(&[1]);
            }
        }
    }
}

/// Live right-anchored `Overlay` Wayland drawer for `KoraAI`.
pub struct KoraAiWaylandApp {
    paths: KoraPaths,
    themes_dir: PathBuf,
    pub cfg: AiConfig,
    pub drawer: AiDrawerState,
    input: TextInput,
    conversation: Vec<ChatMessage>,
    reply_markdown: String,
    scroll_offset: usize,
    scroll_accum_y: f64,
    cancel_flag: Arc<AtomicBool>,
    stream_state: Arc<SharedStreamState>,
    stream_wake_rx: Option<UnixStream>,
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
        let themes_dir = paths.themes_dir();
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
                    theme_name,
                    accent_start,
                    accent_end,
                    screencast_active,
                    ..
                } = snap.message
                {
                    theme = resolve_ai_theme(&themes_dir, mode, &theme_name, accent_start, accent_end);
                    if screencast_active {
                        drawer.on_screencast_active(true);
                    }
                }
                Some(sub)
            }
            Err(_) => None,
        };
        let (stream_wake_rx, stream_wake_tx) = match UnixStream::pair() {
            Ok((rx, tx)) => {
                let _ = rx.set_nonblocking(true);
                let _ = tx.set_nonblocking(true);
                (Some(rx), Some(tx))
            }
            Err(_) => (None, None),
        };
        Self {
            paths: paths.clone(),
            themes_dir,
            cfg,
            drawer,
            input: TextInput::new(),
            conversation: Vec::new(),
            reply_markdown: String::new(),
            scroll_offset: 0,
            scroll_accum_y: 0.0,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            stream_state: Arc::new(SharedStreamState {
                reply: Mutex::new(String::new()),
                dirty: AtomicBool::new(false),
                streaming: AtomicBool::new(false),
                finished_prompt: Mutex::new(None),
                wake_tx: Mutex::new(stream_wake_tx),
            }),
            stream_wake_rx,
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

    fn scrub_conversation(&mut self) {
        for m in &mut self.conversation {
            m.content.zeroize();
        }
        self.conversation.clear();
        self.scroll_offset = 0;
    }

    fn start_streaming_prompt(&mut self, raw_prompt: &str) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Arc::clone(&cancel);
        self.scroll_offset = 0;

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

        self.conversation.push(ChatMessage {
            role: "user".into(),
            content: combined_prompt.clone(),
        });
        while self.conversation.len() > MAX_CONTEXT_MESSAGES {
            self.conversation.remove(0);
        }
        let history_snapshot = self.conversation.clone();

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
        state.notify_ui();

        let _ = thread::Builder::new()
            .name("kora-ai-stream".into())
            .spawn(move || {
                let res = stream_chat_completion(
                    &routed_cfg,
                    api_key.as_deref().map(String::as_str),
                    &history_snapshot,
                    &cancel,
                    |delta| {
                        if let Ok(mut g) = state.reply.lock() {
                            g.push_str(delta);
                        }
                        state.dirty.store(true, Ordering::SeqCst);
                        state.notify_ui();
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
                state.notify_ui();
            });
    }

    fn sync_stream_updates(&mut self, cmds: &mut Vec<SurfaceCommand>) {
        if let Some(rx) = &mut self.stream_wake_rx {
            let mut tmp = [0u8; 64];
            while matches!(rx.read(&mut tmp), Ok(n) if n > 0) {}
        }
        if self.stream_state.dirty.swap(false, Ordering::SeqCst) {
            if let Ok(g) = self.stream_state.reply.lock() {
                self.reply_markdown.clone_from(&g);
            }
            cmds.push(SurfaceCommand::Redraw);
        }
        if let Ok(mut fin) = self.stream_state.finished_prompt.lock() {
            if let Some((prompt, reply, model)) = fin.take() {
                self.conversation.push(ChatMessage {
                    role: "assistant".into(),
                    content: reply.clone(),
                });
                while self.conversation.len() > MAX_CONTEXT_MESSAGES {
                    self.conversation.remove(0);
                }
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

    fn poll_ipc(&mut self, now: Instant, cmds: &mut Vec<SurfaceCommand>) {
        if self.bus_sub.is_none()
            && now.saturating_duration_since(self.last_sub_attempt) >= Duration::from_secs(2)
        {
            self.last_sub_attempt = now;
            if let Ok((sub, snap)) = self.bus.subscribe_nonblocking() {
                if let BusMessage::StateSnapshot {
                    theme: mode,
                    theme_name,
                    accent_start,
                    accent_end,
                    screencast_active,
                    ..
                } = snap.message
                {
                    self.theme = resolve_ai_theme(
                        &self.themes_dir,
                        mode,
                        &theme_name,
                        accent_start,
                        accent_end,
                    );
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
                    self.scrub_conversation();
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
                BusMessage::AppearanceSync {
                    theme,
                    theme_name,
                    accent_start,
                    accent_end,
                    ..
                }
                | BusMessage::StateSnapshot {
                    theme,
                    theme_name,
                    accent_start,
                    accent_end,
                    ..
                } => {
                    self.theme = resolve_ai_theme(
                        &self.themes_dir,
                        theme,
                        &theme_name,
                        accent_start,
                        accent_end,
                    );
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

fn resolve_ai_theme(
    themes_dir: &std::path::Path,
    mode: ThemeMode,
    theme_name: &str,
    accent_start: [u8; 4],
    accent_end: [u8; 4],
) -> KoraTheme {
    let mut t = if !theme_name.trim().is_empty() {
        KoraTheme::resolve(theme_name, themes_dir, mode == ThemeMode::Light, 92, false)
    } else {
        KoraTheme::for_mode(mode)
    };
    if accent_start[3] > 0 {
        t.accent_start = accent_start;
    }
    if accent_end[3] > 0 {
        t.accent_end = accent_end;
    }
    t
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
            SurfaceEvent::WakeupFd => {
                self.poll_ipc(Instant::now(), cmds);
                self.sync_stream_updates(cmds);
            }
            SurfaceEvent::PointerScroll { delta_y } => {
                self.scroll_accum_y += delta_y;
                if self.scroll_accum_y.abs() >= 6.0 {
                    let step = (self.scroll_accum_y.abs() / 6.0).round() as usize;
                    if self.scroll_accum_y > 0.0 {
                        self.scroll_offset = self.scroll_offset.saturating_add(step);
                    } else {
                        self.scroll_offset = self.scroll_offset.saturating_sub(step);
                    }
                    self.scroll_accum_y = 0.0;
                    cmds.push(SurfaceCommand::Redraw);
                }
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
                    if prompt == ":reset" {
                        self.cancel_flag.store(true, Ordering::SeqCst);
                        self.drawer.attachment = None;
                        self.scrub_conversation();
                        self.reply_markdown.zeroize();
                        self.reply_markdown.clear();
                        self.input.scrub();
                        cmds.push(SurfaceCommand::Redraw);
                        return;
                    }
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
        self.sync_stream_updates(cmds);
    }

    fn tick_interval(&self) -> Option<Duration> {
        // Pure 0 Hz idle! Both streaming deltas and IPC broadcasts wake instantly via calloop FDs!
        None
    }

    fn extra_wakeup_fds(&self) -> Vec<OwnedFd> {
        let mut fds = Vec::new();
        if let Some(fd) = self
            .stream_wake_rx
            .as_ref()
            .and_then(|rx| rx.try_clone().ok().map(Into::into))
        {
            fds.push(fd);
        }
        if let Some(fd) = self.bus_sub.as_ref().and_then(|s| s.try_clone_fd().ok()) {
            fds.push(fd);
        }
        fds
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
        let turns = self.conversation.len() / 2;
        let streaming_tag = if self.stream_state.streaming.load(Ordering::Relaxed) {
            " · streaming...".to_string()
        } else if self.drawer.incognito {
            " · incognito".to_string()
        } else if turns > 0 {
            format!(" · {turns}t")
        } else {
            String::new()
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
        let visible_cap = ((max_text_y - y).max(0) / line_step) as usize;

        let mut wrapped_lines: Vec<String> = Vec::new();
        for raw_line in self.reply_markdown.lines() {
            if raw_line.is_empty() {
                wrapped_lines.push(String::new());
            } else {
                wrapped_lines.extend(soft_wrap_line(raw_line, wrap_cols));
            }
        }
        let max_scroll = wrapped_lines.len().saturating_sub(visible_cap);
        if self.scroll_offset > max_scroll {
            self.scroll_offset = max_scroll;
        }
        for line in wrapped_lines
            .iter()
            .skip(self.scroll_offset)
            .take(visible_cap)
        {
            if !line.is_empty() {
                canvas.draw_text_faded(
                    &mut self.atlas,
                    line,
                    sc(18),
                    y + sc(15),
                    (w - sc(36)).max(32),
                    13.5 * s,
                    self.theme.text_primary,
                );
            }
            y += line_step;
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
            "Ask KoraAI... (:send, :reset, wheel scrolls)".to_string()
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
