//! Live Wayland GUI window (`xdg_toplevel` or Quake `zwlr_layer_shell_v1`) wired directly
//! to [`PtyTerminalSession`], [`CpuShmTermRenderer`], `kora-input` IME, and Prod/Paste guards.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use kora_draw::font_cache::MappedFontSet;
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_input::KeyEvent;
use kora_theme::palette::{KoraTheme, ThemeMode};
use kora_theme::paths::KoraPaths;
use kora_wl::{
    LayerAnchor, LayerKind, ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole,
    WaylandSurfaceApp,
};

use crate::guards::inspect_prod_cursor_line;
use crate::pty_session::PtyTerminalSession;
use crate::renderer::{CpuShmTermRenderer, IdleAwareCursor, TermRenderer};

pub struct KoraShellWaylandApp {
    session: PtyTerminalSession,
    renderer: CpuShmTermRenderer,
    atlas: GlyphAtlas,
    theme: KoraTheme,
    cursor: IdleAwareCursor,
    last_prod_warn_line: Option<String>,
}

impl KoraShellWaylandApp {
    pub fn new(paths: &KoraPaths, session: PtyTerminalSession) -> Self {
        let fonts = MappedFontSet::load_or_discover(&paths.font_cache_file(), "JetBrains Mono");
        Self {
            session,
            renderer: CpuShmTermRenderer::new(14.0, 120),
            atlas: GlyphAtlas::new(fonts),
            theme: KoraTheme::for_mode(ThemeMode::Dark),
            cursor: IdleAwareCursor::new(Instant::now()),
            last_prod_warn_line: None,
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
            SurfaceEvent::Key { event, .. } => {
                self.cursor.on_input(now);
                if event == KeyEvent::Enter && self.session.prod_danger {
                    let line = self
                        .session
                        .vt
                        .lock()
                        .map(|g| g.current_cursor_line())
                        .unwrap_or_default();
                    if inspect_prod_cursor_line(&line).is_some()
                        && self.last_prod_warn_line.as_deref() != Some(line.as_str())
                    {
                        // Soft guard: require a second Enter confirmation on destructive prod command!
                        self.last_prod_warn_line = Some(line);
                        cmds.push(SurfaceCommand::Redraw);
                        return;
                    }
                    self.last_prod_warn_line = None;
                }
                if let Some(bytes) = key_event_to_vt_bytes(&event) {
                    #[cfg(target_os = "linux")]
                    let _ = self.session.write_input(&bytes);
                }
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::ImeCommit { text } => {
                self.cursor.on_input(now);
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
        let pty_dirty = self.session.dirty.swap(false, Ordering::SeqCst);
        let cursor_changed = self.cursor.tick(now).is_some();
        if pty_dirty || cursor_changed {
            cmds.push(SurfaceCommand::Redraw);
        }
    }

    fn tick_interval(&self) -> Option<Duration> {
        Some(Duration::from_millis(16))
    }

    fn render(&mut self, slot: &mut ShmBufferSlot, width: u32, height: u32, _scale_120: u32) -> bool {
        let Ok(vt) = self.session.vt.lock() else {
            return false;
        };
        if vt.is_synchronized_output() {
            return false;
        }
        self.renderer
            .render_terminal(&vt, &mut self.atlas, &self.theme, self.cursor.is_visible());
        slot.ensure_size(width, height);
        let (rw, rh) = self.renderer.slot.dimensions();
        let copy_w = width.min(rw) as usize;
        let copy_h = height.min(rh) as usize;
        let src = self.renderer.slot.pixels();
        let corners = kora_draw::canvas::CornerMaskTable::new();
        let canvas = slot.canvas(&corners);
        for y in 0..copy_h {
            let s_off = y * (rw as usize) * 4;
            let d_off = y * (width as usize) * 4;
            let n = copy_w * 4;
            if s_off + n <= src.len() && d_off + n <= canvas.pixels.len() {
                canvas.pixels[d_off..d_off + n].copy_from_slice(&src[s_off..s_off + n]);
            }
        }
        true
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
