//! Live Wayland GUI window (`xdg_toplevel` or Quake `zwlr_layer_shell_v1`) wired directly
//! to [`PtyTerminalSession`], [`CpuShmTermRenderer`], `kora-input` IME, `0 Hz` FD-driven IPC
//! & PTY wakeup, scrollback wheel browsing, full 14-theme sync, Smart Paste Guard, and Prod Guard.

use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use kora_draw::font_cache::MappedFontSet;
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_input::KeyEvent;
use kora_ipc::{BusMessage, IpcSubscription, KoraBusClient};
use kora_theme::palette::{KoraTheme, ThemeMode};
use kora_theme::paths::KoraPaths;
use kora_wl::{
    LayerAnchor, LayerKind, ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole,
    WaylandSurfaceApp,
};

use crate::guards::{inspect_paste_payload, inspect_prod_cursor_line, is_trojan_bidi};
use crate::pty_session::PtyTerminalSession;
use crate::renderer::{CpuShmTermRenderer, IdleAwareCursor, TermRenderer};

pub struct KoraShellWaylandApp {
    session: PtyTerminalSession,
    renderer: CpuShmTermRenderer,
    atlas: GlyphAtlas,
    theme: KoraTheme,
    themes_dir: PathBuf,
    cursor: IdleAwareCursor,
    scroll_offset: usize,
    scroll_accum_y: f64,
    last_prod_warn_line: Option<String>,
    pending_paste: Option<String>,
    warn_banner: Option<String>,
    bus_client: KoraBusClient,
    bus_sub: Option<IpcSubscription>,
    last_sub_attempt: Instant,
    is_quake: bool,
}

impl KoraShellWaylandApp {
    pub fn new(paths: &KoraPaths, session: PtyTerminalSession) -> Self {
        Self::new_with_mode(paths, session, false)
    }

    pub fn new_with_mode(paths: &KoraPaths, session: PtyTerminalSession, is_quake: bool) -> Self {
        let fonts = MappedFontSet::load_or_discover(&paths.font_cache_file(), "JetBrains Mono");
        let themes_dir = paths.themes_dir();
        let bus_client = KoraBusClient::new(paths.bus_socket(), "kora-shell");
        let mut theme = KoraTheme::for_mode(ThemeMode::Dark);
        let bus_sub = match bus_client.subscribe_nonblocking() {
            Ok((sub, snap)) => {
                if let BusMessage::StateSnapshot {
                    theme: mode,
                    theme_name,
                    accent_start,
                    accent_end,
                    ..
                } = snap.message
                {
                    theme = resolve_shell_theme(&themes_dir, mode, &theme_name, accent_start, accent_end);
                }
                Some(sub)
            }
            Err(_) => None,
        };
        let now = Instant::now();
        Self {
            session,
            renderer: CpuShmTermRenderer::new(14.0, 120),
            atlas: GlyphAtlas::new(fonts),
            theme,
            themes_dir,
            cursor: IdleAwareCursor::new(now),
            scroll_offset: 0,
            scroll_accum_y: 0.0,
            last_prod_warn_line: None,
            pending_paste: None,
            warn_banner: None,
            bus_client,
            bus_sub,
            last_sub_attempt: now,
            is_quake,
        }
    }

    #[must_use]
    pub fn toplevel_role() -> SurfaceRole {
        SurfaceRole::Toplevel {
            app_id: "io.kora.KoraShell".into(),
            title: "KoraShell".into(),
            width: 960,
            height: 600,
        }
    }

    #[must_use]
    pub fn quake_role() -> SurfaceRole {
        SurfaceRole::Layer {
            namespace: "kora-shell-quake".into(),
            layer: LayerKind::Overlay,
            anchor: LayerAnchor::TOP_BAR,
            width: 0,
            height: 420,
            exclusive_zone: 0,
            exclusive_keyboard: true,
            click_through: false,
            request_blur: true,
        }
    }

    fn poll_ipc(&mut self, now: Instant, cmds: &mut Vec<SurfaceCommand>) {
        if self.bus_sub.is_none()
            && now.saturating_duration_since(self.last_sub_attempt) >= Duration::from_secs(2)
        {
            self.last_sub_attempt = now;
            if let Ok((sub, snap)) = self.bus_client.subscribe_nonblocking() {
                if let BusMessage::StateSnapshot {
                    theme: mode,
                    theme_name,
                    accent_start,
                    accent_end,
                    ..
                } = snap.message
                {
                    self.theme = resolve_shell_theme(
                        &self.themes_dir,
                        mode,
                        &theme_name,
                        accent_start,
                        accent_end,
                    );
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
                    self.theme = resolve_shell_theme(
                        &self.themes_dir,
                        theme,
                        &theme_name,
                        accent_start,
                        accent_end,
                    );
                    cmds.push(SurfaceCommand::Redraw);
                }
                BusMessage::ShellInsertCommand { command, pane_id }
                    if pane_id
                        .as_deref()
                        .is_none_or(|target| target == self.session.pane_id) =>
                {
                    // Strictly guarantee zero CR/LF so inserted commands NEVER auto-execute!
                    let safe: String = command
                        .chars()
                        .filter(|&c| c != '\r' && c != '\n')
                        .collect();
                    if !safe.is_empty() {
                        self.scroll_offset = 0;
                        #[cfg(target_os = "linux")]
                        let _ = self.session.write_input(safe.as_bytes());
                        cmds.push(SurfaceCommand::Redraw);
                    }
                }
                BusMessage::QuakeToggle if self.is_quake => {
                    cmds.push(SurfaceCommand::HideAndReleaseShm);
                    cmds.push(SurfaceCommand::Exit);
                }
                _ => {}
            }
        }
    }
}

fn resolve_shell_theme(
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

impl WaylandSurfaceApp for KoraShellWaylandApp {
    fn on_event(&mut self, ev: SurfaceEvent, cmds: &mut Vec<SurfaceCommand>) {
        let now = Instant::now();
        match ev {
            SurfaceEvent::Configured {
                width,
                height,
                scale_120,
            } => {
                self.renderer = CpuShmTermRenderer::new(14.0, scale_120);
                let (cw, ch) = self.renderer.cell_pitch();
                let phys_w = kora_wl::logical_to_physical(width as i32, scale_120) as u32;
                let phys_h = kora_wl::logical_to_physical(height as i32, scale_120) as u32;
                let cols = (phys_w / cw.max(1)).max(20) as u16;
                let rows = (phys_h / ch.max(1)).max(6) as u16;
                #[cfg(target_os = "linux")]
                self.session.resize(cols, rows);
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::WakeupFd => {
                #[cfg(unix)]
                self.session.drain_wakeup_bytes();
                if self.session.exited.load(Ordering::SeqCst) {
                    cmds.push(SurfaceCommand::Exit);
                    return;
                }
                self.poll_ipc(now, cmds);
                if self.session.dirty.swap(false, Ordering::SeqCst) {
                    cmds.push(SurfaceCommand::Redraw);
                }
            }
            SurfaceEvent::PointerScroll { delta_y } => {
                self.scroll_accum_y += delta_y;
                if self.scroll_accum_y.abs() >= 6.0 {
                    let lines = (self.scroll_accum_y.abs() / 6.0).round() as usize;
                    let max_scroll = self
                        .session
                        .vt
                        .lock()
                        .map(|vt| vt.scrollback().total_lines())
                        .unwrap_or(0);
                    if self.scroll_accum_y < 0.0 {
                        // Wheel up -> scroll further back into history
                        self.scroll_offset = (self.scroll_offset + lines).min(max_scroll);
                    } else {
                        // Wheel down -> return toward live screen
                        self.scroll_offset = self.scroll_offset.saturating_sub(lines);
                    }
                    self.scroll_accum_y = 0.0;
                    cmds.push(SurfaceCommand::Redraw);
                }
            }
            SurfaceEvent::Key { event, .. } => {
                self.cursor.on_input(now);
                self.scroll_offset = 0;
                let is_submit_key = matches!(
                    event,
                    KeyEvent::Enter
                        | KeyEvent::Ctrl('m')
                        | KeyEvent::Ctrl('M')
                        | KeyEvent::Ctrl('j')
                        | KeyEvent::Ctrl('J')
                );
                if event == KeyEvent::Escape
                    && (self.pending_paste.is_some() || self.warn_banner.is_some())
                {
                    self.pending_paste = None;
                    self.last_prod_warn_line = None;
                    self.warn_banner = None;
                    cmds.push(SurfaceCommand::Redraw);
                    return;
                }
                if is_submit_key {
                    if let Some(sanitized_paste) = self.pending_paste.take() {
                        self.warn_banner = None;
                        #[cfg(target_os = "linux")]
                        let _ = self.session.write_input(sanitized_paste.as_bytes());
                        cmds.push(SurfaceCommand::Redraw);
                        return;
                    }
                    if self.session.prod_danger {
                        let line = self
                            .session
                            .vt
                            .lock()
                            .map(|g| g.current_cursor_line())
                            .unwrap_or_default();
                        if let Some(pat) = inspect_prod_cursor_line(&line) {
                            if self.last_prod_warn_line.as_deref() != Some(line.as_str()) {
                                self.last_prod_warn_line = Some(line);
                                self.warn_banner = Some(format!(
                                    "PROD GUARD [{pat}]: Press Enter again to confirm or Esc to dismiss"
                                ));
                                cmds.push(SurfaceCommand::Redraw);
                                return;
                            }
                        }
                        self.last_prod_warn_line = None;
                        self.warn_banner = None;
                    }
                }
                if let Some(bytes) = key_event_to_vt_bytes(&event) {
                    #[cfg(target_os = "linux")]
                    let _ = self.session.write_input(&bytes);
                }
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::ImeCommit { text } => {
                self.cursor.on_input(now);
                self.scroll_offset = 0;
                if text.chars().count() > 1 || text.chars().any(is_trojan_bidi) {
                    let insp = inspect_paste_payload(&text);
                    if insp.requires_confirmation() {
                        self.warn_banner = Some(format!(
                            "PASTE GUARD ({:?}): Press Enter to insert sanitized paste or Esc to cancel",
                            insp.risks
                        ));
                        self.pending_paste = Some(insp.sanitized_text);
                        cmds.push(SurfaceCommand::Redraw);
                        return;
                    }
                }
                #[cfg(target_os = "linux")]
                let _ = self.session.write_input(text.as_bytes());
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::CloseRequested => cmds.push(SurfaceCommand::Exit),
            _ => {}
        }
    }

    fn on_tick(&mut self, now: Instant, cmds: &mut Vec<SurfaceCommand>) {
        if self.session.exited.load(Ordering::SeqCst) {
            cmds.push(SurfaceCommand::Exit);
            return;
        }
        self.poll_ipc(now, cmds);
        let pty_dirty = self.session.dirty.swap(false, Ordering::SeqCst);
        let cursor_changed = self.cursor.tick(now).is_some();
        if pty_dirty || cursor_changed {
            cmds.push(SurfaceCommand::Redraw);
        }
    }

    fn tick_interval(&self) -> Option<Duration> {
        let now = Instant::now();
        if self.session.dirty.load(Ordering::Relaxed) {
            Some(Duration::from_millis(16))
        } else if !self.cursor.is_frozen_idle(now) {
            Some(Duration::from_millis(500))
        } else {
            // Cursor frozen solid after 10s & PTY + IPC wake immediately via calloop FDs!
            None
        }
    }

    fn extra_wakeup_fds(&self) -> Vec<OwnedFd> {
        let mut fds = Vec::new();
        #[cfg(unix)]
        if let Some(fd) = self.session.try_clone_wakeup_fd() {
            fds.push(fd);
        }
        if let Some(fd) = self.bus_sub.as_ref().and_then(|s| s.try_clone_fd().ok()) {
            fds.push(fd);
        }
        fds
    }

    fn render(&mut self, slot: &mut ShmBufferSlot, width: u32, height: u32, _scale_120: u32) -> bool {
        let Ok(vt) = self.session.vt.lock() else {
            return false;
        };
        if vt.is_synchronized_output() {
            return false;
        }
        self.renderer.render_into_slot_with_options(
            slot,
            &vt,
            &mut self.atlas,
            &self.theme,
            self.cursor.is_visible(),
            Some((width, height)),
            self.warn_banner.as_deref(),
            self.scroll_offset,
        )
    }
}

fn key_event_to_vt_bytes(ev: &KeyEvent) -> Option<Vec<u8>> {
    match ev {
        KeyEvent::Char(c) => Some(c.to_string().into_bytes()),
        KeyEvent::Enter => Some(vec![b'\r']),
        KeyEvent::Backspace => Some(vec![0x7F]),
        KeyEvent::Delete => Some(b"\x1b[3~".to_vec()),
        KeyEvent::Tab => Some(vec![b'\t']),
        KeyEvent::BackTab => Some(b"\x1b[Z".to_vec()),
        KeyEvent::Escape => Some(vec![0x1B]),
        KeyEvent::Up => Some(b"\x1b[A".to_vec()),
        KeyEvent::Down => Some(b"\x1b[B".to_vec()),
        KeyEvent::Right => Some(b"\x1b[C".to_vec()),
        KeyEvent::Left => Some(b"\x1b[D".to_vec()),
        KeyEvent::Home => Some(b"\x1b[H".to_vec()),
        KeyEvent::End => Some(b"\x1b[F".to_vec()),
        KeyEvent::Ctrl(c) => {
            let b = c.to_ascii_lowercase() as u8;
            if b.is_ascii_lowercase() {
                Some(vec![b - b'a' + 1])
            } else {
                None
            }
        }
    }
}
