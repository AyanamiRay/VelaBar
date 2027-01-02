//! Decoupled `TermRenderer` trait supporting:
//! - Phase 1 `CpuShmTermRenderer` (`wl_shm` + Cell Pitch Snapping + row-level dirty `damage_buffer`
//!   + scrollback viewport compositing + `1 Hz -> 10s 0 Hz` cursor).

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

    /// Returns `true` once the cursor is solid-frozen (`>= 10s` idle -> `0 Hz` timer wakeup!).
    #[must_use]
    pub fn is_frozen_idle(&self, now: Instant) -> bool {
        self.blink_on && now.saturating_duration_since(self.last_input) >= Duration::from_secs(10)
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

/// Pure-CPU `wl_shm` renderer with fractional HiDPI Cell Pitch Snapping and row-level dirty diffing.
pub struct CpuShmTermRenderer {
    pub slot: ShmBufferSlot,
    corners: CornerMaskTable,
    cell_w: u32,
    cell_h: u32,
    font_px: f32,
    last_dims: (u32, u32),
    last_theme_sig: u64,
    last_banner: Option<String>,
    last_scroll_offset: usize,
    last_row_hashes: Vec<u64>,
    last_cursor: Option<(usize, usize, bool)>,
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
            last_dims: (0, 0),
            last_theme_sig: 0,
            last_banner: None,
            last_scroll_offset: 0,
            last_row_hashes: Vec::new(),
            last_cursor: None,
        }
    }

    pub fn invalidate_cache(&mut self) {
        self.last_row_hashes.clear();
        self.last_dims = (0, 0);
    }

    pub fn render_into_slot(
        &mut self,
        slot: &mut ShmBufferSlot,
        vt: &TerminalState,
        atlas: &mut GlyphAtlas,
        theme: &KoraTheme,
        cursor_visible: bool,
    ) {
        self.render_into_slot_with_options(slot, vt, atlas, theme, cursor_visible, None, None, 0);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_into_slot_with_options(
        &mut self,
        slot: &mut ShmBufferSlot,
        vt: &TerminalState,
        atlas: &mut GlyphAtlas,
        theme: &KoraTheme,
        cursor_visible: bool,
        target_phys_size: Option<(u32, u32)>,
        warn_banner: Option<&str>,
        scroll_offset: usize,
    ) -> bool {
        let grid_w = (vt.cols() as u32).saturating_mul(self.cell_w).max(64);
        let grid_h = (vt.rows() as u32).saturating_mul(self.cell_h).max(32);
        let (w, h) = match target_phys_size {
            Some((pw, ph)) => (pw.max(grid_w).max(64), ph.max(grid_h).max(32)),
            None => (grid_w, grid_h),
        };
        let theme_sig = hash_theme_sig(theme);
        let full_redraw = self.last_dims != (w, h)
            || self.last_theme_sig != theme_sig
            || self.last_banner.as_deref() != warn_banner
            || self.last_scroll_offset != scroll_offset
            || self.last_row_hashes.len() != vt.rows()
            || !slot.is_mapped()
            || scroll_offset > 0
            || warn_banner.is_some();

        slot.ensure_size(w, h);
        let cw = self.cell_w as i32;
        let ch = self.cell_h as i32;
        let bg = kora_theme::palette::premul_argb8888(theme.surface_0);

        if scroll_offset > 0 {
            let mut canvas = slot.canvas(&self.corners);
            canvas.clear_rect(Rect::new(0, 0, w as i32, h as i32), bg);
            let hist_lines = vt.scrollback().tail_text(scroll_offset);
            let total_rows = vt.rows();
            let take_hist = hist_lines.len().min(total_rows);
            for (r_idx, line) in hist_lines.iter().take(take_hist).enumerate() {
                let y = (r_idx as i32) * ch;
                let baseline = y + (ch * 4) / 5;
                canvas.draw_text_faded(
                    atlas,
                    line,
                    0,
                    baseline,
                    w as i32,
                    self.font_px,
                    theme.text_muted,
                );
            }
            let remaining = total_rows.saturating_sub(take_hist);
            let mut buf = [0u8; 4];
            for (i, row) in vt.grid().iter().take(remaining).enumerate() {
                let y = ((take_hist + i) as i32) * ch;
                let baseline = y + (ch * 4) / 5;
                for (c_idx, cell) in row.cells.iter().enumerate() {
                    let c = cell.as_char();
                    if c == ' ' && cell.bg == 0 {
                        continue;
                    }
                    let x = (c_idx as i32) * cw;
                    if cell.bg != 0 {
                        canvas.draw_elevated_pill(
                            Rect::new(x, y, cw, ch),
                            0,
                            unpack_argb(cell.bg),
                            None,
                            None,
                        );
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
            // Scrollback indicator pill in top-right corner
            let tag = format!("SCROLLBACK -{scroll_offset} (any key returns)");
            let pill_w = ((w as i32) / 2).clamp(180, 320);
            let pill_h = (ch + 8).max(24);
            canvas.draw_elevated_pill(
                Rect::new((w as i32 - pill_w - 8).max(8), 6, pill_w, pill_h),
                8,
                theme.surface_2,
                Some(theme.specular_top),
                Some(theme.accent_start),
            );
            canvas.draw_text_faded(
                atlas,
                &tag,
                (w as i32 - pill_w).max(16),
                6 + (pill_h * 3) / 4,
                (pill_w - 16).max(32),
                (self.font_px * 0.85).max(10.5),
                theme.accent_start,
            );
            slot.mark_damage(Rect::new(0, 0, w as i32, h as i32));
            self.last_dims = (w, h);
            self.last_theme_sig = theme_sig;
            self.last_banner = warn_banner.map(String::from);
            self.last_scroll_offset = scroll_offset;
            self.last_row_hashes.clear();
            self.last_cursor = None;
            return true;
        }

        let (cx, cy) = vt.cursor();
        let cur_cursor = Some((cx, cy, cursor_visible));
        let prev_cursor = self.last_cursor;
        let mut new_hashes = Vec::with_capacity(vt.rows());
        let mut dirty_rows = Vec::new();

        for (r_idx, row) in vt.grid().iter().enumerate() {
            let mut h_val = hash_row(row);
            if cursor_visible && r_idx == cy {
                h_val ^= (cx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA5A5_5A5A;
            }
            new_hashes.push(h_val);
            let cursor_changed = prev_cursor != cur_cursor;
            let cursor_touched = cursor_changed
                && (prev_cursor.is_some_and(|(_, py, _)| py == r_idx) || cy == r_idx);
            let changed = full_redraw
                || self.last_row_hashes.get(r_idx).copied() != Some(h_val)
                || cursor_touched;
            if changed {
                dirty_rows.push(r_idx);
            }
        }

        if dirty_rows.is_empty() && !full_redraw {
            return false;
        }

        let mut damage_rects = Vec::new();
        {
            let mut canvas = slot.canvas(&self.corners);
            if full_redraw {
                canvas.clear_rect(Rect::new(0, 0, w as i32, h as i32), bg);
            }
            let mut buf = [0u8; 4];

            for &r_idx in &dirty_rows {
                let row = &vt.grid()[r_idx];
                let y = (r_idx as i32) * ch;
                if !full_redraw {
                    canvas.clear_rect(Rect::new(0, y, w as i32, ch), bg);
                }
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
                if !full_redraw {
                    damage_rects.push(Rect::new(0, y, w as i32, ch));
                }
            }

            if cursor_visible {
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
        }

        if full_redraw {
            slot.mark_damage(Rect::new(0, 0, w as i32, h as i32));
        } else {
            for r in damage_rects {
                slot.mark_damage(r);
            }
        }

        self.last_dims = (w, h);
        self.last_theme_sig = theme_sig;
        self.last_banner = warn_banner.map(String::from);
        self.last_scroll_offset = 0;
        self.last_row_hashes = new_hashes;
        self.last_cursor = cur_cursor;
        true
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

fn hash_row(row: &kora_vt::page::LineRow) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for cell in &row.cells {
        h ^= u64::from(cell.ch);
        h = h.wrapping_mul(0x100_0000_01b3);
        h ^= u64::from(cell.fg) ^ (u64::from(cell.bg) << 32);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

fn hash_theme_sig(t: &KoraTheme) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in t
        .surface_0
        .into_iter()
        .chain(t.text_primary)
        .chain(t.accent_start)
        .chain(t.danger)
    {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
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
    fn cpu_term_renderer_renders_grid_skips_clean_rows_and_cursor_halts_after_10s() {
        let mut vt = TerminalState::new(40, 12, 256);
        vt.feed_bytes(b"Hello KoraShell\r\n");
        let mut renderer = CpuShmTermRenderer::new(14.0, 150); // 125% fractional HiDPI
        let mut atlas = GlyphAtlas::new(MappedFontSet::empty());
        let theme = KoraTheme::for_mode(ThemeMode::Dark);
        let mut slot = ShmBufferSlot::new();
        assert!(renderer.render_into_slot_with_options(
            &mut slot, &vt, &mut atlas, &theme, true, None, None, 0
        ));
        assert!(slot.byte_len() > 0);
        // Identical frame is skipped with zero redundant work
        assert!(!renderer.render_into_slot_with_options(
            &mut slot, &vt, &mut atlas, &theme, true, None, None, 0
        ));

        let t0 = Instant::now();
        let mut cur = IdleAwareCursor::new(t0);
        assert_eq!(cur.tick(t0 + Duration::from_millis(600)), Some(false));
        assert_eq!(cur.tick(t0 + Duration::from_secs(11)), Some(true));
        assert!(cur.is_frozen_idle(t0 + Duration::from_secs(11)));
        assert_eq!(cur.tick(t0 + Duration::from_secs(12)), None);
    }
}
