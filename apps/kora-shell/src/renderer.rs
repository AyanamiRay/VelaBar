//! Decoupled `TermRenderer` trait supporting:
//! - Phase 1 `CpuShmTermRenderer` (`wl_shm` + Cell Pitch Snapping + `1 Hz -> 10s 0 Hz` cursor)
//! - Phase 2 optional GPU/DMA-BUF backend descriptor + Kitty Graphics protocol hook.

use std::time::{Duration, Instant};

use kora_draw::canvas::CornerMaskTable;
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_draw::{snap_cell_pitch, Rect};
use kora_theme::palette::KoraTheme;
use kora_vt::TerminalState;
use kora_wl::ShmBufferSlot;

/// Pluggable terminal surface rendering backend (`wl_shm` CPU vs Phase 2 GPU/DMA-BUF).
pub trait TermRenderer {
    fn backend_name(&self) -> &'static str;
    fn cell_pitch(&self) -> (u32, u32);
    fn render_terminal(
        &mut self,
        vt: &TerminalState,
        atlas: &mut GlyphAtlas,
        theme: &KoraTheme,
        cursor_visible: bool,
    );
}

/// Natural `1 Hz` cursor blink timer that automatically stops (`0 Hz`) after 10 seconds
/// of keyboard inactivity so idle terminal windows wake the CPU 0 times per second!
#[derive(Debug, Clone)]
pub struct IdleAwareCursor {
    last_input: Instant,
    blink_on: bool,
    last_toggle: Instant,
}

impl IdleAwareCursor {
    #[must_use]
    pub fn new(now: Instant) -> Self {
        Self {
            last_input: now,
            blink_on: true,
            last_toggle: now,
        }
    }

    pub fn on_input(&mut self, now: Instant) {
        self.last_input = now;
        self.blink_on = true;
        self.last_toggle = now;
    }

    /// Returns `Some(visible)` if the cursor visibility changed, or `None` when idle (`0 Hz`).
    pub fn tick(&mut self, now: Instant) -> Option<bool> {
        if now.saturating_duration_since(self.last_input) >= Duration::from_secs(10) {
            if !self.blink_on {
                self.blink_on = true;
                return Some(true);
            }
            return None; // Frozen solid after 10s -> 0 Hz wakeups!
        }
        if now.saturating_duration_since(self.last_toggle) >= Duration::from_millis(500) {
            self.blink_on = !self.blink_on;
            self.last_toggle = now;
            return Some(self.blink_on);
        }
        None
    }

    #[must_use]
    pub const fn is_visible(&self) -> bool {
        self.blink_on
    }
}

/// Pure-CPU `wl_shm` renderer with fractional HiDPI Cell Pitch Snapping.
pub struct CpuShmTermRenderer {
    pub slot: ShmBufferSlot,
    corners: CornerMaskTable,
    cell_w: u32,
    cell_h: u32,
    font_px: f32,
}

impl CpuShmTermRenderer {
    #[must_use]
    pub fn new(logical_font_px: f32, scale_120: u32) -> Self {
        let clamped_scale = scale_120.max(60);
        let (cell_w, cell_h) =
            snap_cell_pitch(logical_font_px * 0.6, logical_font_px * 1.35, clamped_scale);
        let font_px = logical_font_px * (clamped_scale as f32 / 120.0);
        Self {
            slot: ShmBufferSlot::new(),
            corners: CornerMaskTable::new(),
            cell_w,
            cell_h,
            font_px,
        }
    }

    pub fn render_into_slot(
        &self,
        slot: &mut ShmBufferSlot,
        vt: &TerminalState,
        atlas: &mut GlyphAtlas,
        theme: &KoraTheme,
        cursor_visible: bool,
    ) {
        self.render_into_slot_with_banner(slot, vt, atlas, theme, cursor_visible, None, None);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_into_slot_with_banner(
        &self,
        slot: &mut ShmBufferSlot,
        vt: &TerminalState,
        atlas: &mut GlyphAtlas,
        theme: &KoraTheme,
        cursor_visible: bool,
        target_phys_size: Option<(u32, u32)>,
        warn_banner: Option<&str>,
    ) {
        let grid_w = (vt.cols() as u32).saturating_mul(self.cell_w).max(64);
        let grid_h = (vt.rows() as u32).saturating_mul(self.cell_h).max(32);
        let (w, h) = match target_phys_size {
            Some((pw, ph)) => (pw.max(grid_w).max(64), ph.max(grid_h).max(32)),
            None => (grid_w, grid_h),
        };
        slot.ensure_size(w, h);
        let mut canvas = slot.canvas(&self.corners);
        let bg = kora_theme::palette::premul_argb8888(theme.surface_0);
        canvas.clear_rect(Rect::new(0, 0, w as i32, h as i32), bg);

        let cw = self.cell_w as i32;
        let ch = self.cell_h as i32;
        let mut buf = [0u8; 4];

        for (r_idx, row) in vt.grid().iter().enumerate() {
            let y = (r_idx as i32) * ch;
            let baseline = y + (ch * 4) / 5;
            for (c_idx, cell) in row.cells.iter().enumerate() {
                let c = cell.as_char();
                if c == ' ' && cell.bg == 0 {
                    continue;
                }
                let x = (c_idx as i32) * cw;
                if cell.bg != 0 {
                    let bgr = unpack_argb(cell.bg);
                    canvas.draw_elevated_pill(Rect::new(x, y, cw, ch), 0, bgr, None, None);
                }
                if c != ' ' {
                    let fg = if cell.fg != 0 {
                        unpack_argb(cell.fg)
                    } else {
                        theme.text_primary
                    };
                    let s = c.encode_utf8(&mut buf);
                    canvas.draw_text_faded(atlas, s, x, baseline, cw + 2, self.font_px, fg);
                }
            }
        }

        if cursor_visible {
            let (cx, cy) = vt.cursor();
            let bar_w = 2.max(cw / 5);
            let rx = ((cx as i32) * cw).min((w as i32 - bar_w).max(0));
            let ry = ((cy as i32) * ch).min((h as i32 - ch.max(2)).max(0));
            canvas.draw_elevated_pill(
                Rect::new(rx, ry, bar_w, ch),
                1,
                theme.accent_start,
                None,
                None,
            );
        }

        if let Some(banner) = warn_banner {
            let bh = (ch + 12).max(28);
            let bw = (w as i32 - 16).max(48);
            canvas.draw_elevated_pill(
                Rect::new(8, 6, bw, bh),
                8,
                theme.surface_2,
                Some(theme.specular_top),
                Some(theme.danger),
            );
            canvas.draw_text_faded(
                atlas,
                banner,
                18,
                6 + (bh * 3) / 4,
                (bw - 20).max(24),
                (self.font_px * 0.92).max(11.0),
                theme.danger,
            );
        }

        slot.mark_damage(Rect::new(0, 0, w as i32, h as i32));
    }
}

impl TermRenderer for CpuShmTermRenderer {
    fn backend_name(&self) -> &'static str {
        "cpu-wl-shm"
    }

    fn cell_pitch(&self) -> (u32, u32) {
        (self.cell_w, self.cell_h)
    }

    fn render_terminal(
        &mut self,
        vt: &TerminalState,
        atlas: &mut GlyphAtlas,
        theme: &KoraTheme,
        cursor_visible: bool,
    ) {
        let mut temp_slot = std::mem::take(&mut self.slot);
        self.render_into_slot(&mut temp_slot, vt, atlas, theme, cursor_visible);
        self.slot = temp_slot;
    }
}

fn unpack_argb(v: u32) -> [u8; 4] {
    [
        ((v >> 16) & 0xFF) as u8,
        ((v >> 8) & 0xFF) as u8,
        (v & 0xFF) as u8,
        ((v >> 24) & 0xFF) as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use kora_draw::font_cache::MappedFontSet;
    use kora_theme::palette::ThemeMode;

    #[test]
    fn cpu_term_renderer_renders_grid_and_cursor_halts_after_10s() {
        let mut vt = TerminalState::new(40, 12, 256);
        vt.feed_bytes(b"Hello KoraShell\r\n");
        let mut renderer = CpuShmTermRenderer::new(14.0, 150); // 125% fractional HiDPI
        let mut atlas = GlyphAtlas::new(MappedFontSet::empty());
        let theme = KoraTheme::for_mode(ThemeMode::Dark);
        renderer.render_terminal(&vt, &mut atlas, &theme, true);
        assert!(renderer.slot.byte_len() > 0);

        let t0 = Instant::now();
        let mut cur = IdleAwareCursor::new(t0);
        assert_eq!(cur.tick(t0 + Duration::from_millis(600)), Some(false));
        // After 10s idle, cursor restores solid on and stops blinking (0 Hz)
        assert_eq!(cur.tick(t0 + Duration::from_secs(11)), Some(true));
        assert_eq!(cur.tick(t0 + Duration::from_secs(12)), None);
    }
}
