//! Zero-`tiny-skia` Premultiplied `ARGB8888` (`[B, G, R, A]`) software renderer for Kora.
//!
//! Includes:
//! - Concentric corner radii via 256-byte (`16×16`) 8× supersampled corner templates
//! - Branchless premultiplied alpha blending + `1.5%` 4×4 Bayer anti-banding dither
//! - `14px` smooth right-edge text alpha fade
//! - Built-in `1.75px` geometric vector UI icons (volume, wifi, bluetooth, lock, search,
//!   AI sparkles, copy, close, coffee, bell, clipboard, power) for crisp Nerd-Font-free UI.

use kora_theme::palette::premul_argb8888;

use crate::glyph_atlas::GlyphAtlas;
use crate::icon_atlas::RgbaIcon;
use crate::Rect;

const MAX_CORNER_RADIUS: usize = 16;

const BAYER_4X4: [[i16; 4]; 4] = [
    [-3, 1, -2, 2],
    [3, -1, 3, -1],
    [-2, 2, -3, 1],
    [3, 0, 2, -2],
];

/// Built-in crisp `1.75px` geometric vector UI glyphs (zero Nerd Font dependency!).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiGlyph {
    KoraMark,
    Search,
    Lock,
    Volume,
    Muted,
    Wifi,
    Battery,
    Bell,
    Coffee,
    SparkleAi,
    Clipboard,
    Power,
    Close,
}

/// Precomputed `16×16` (`256 B`) 8× supersampled top-left corner coverage masks for radii `0..=16`.
pub struct CornerMaskTable {
    masks: [[u8; 256]; MAX_CORNER_RADIUS + 1],
}

impl Default for CornerMaskTable {
    fn default() -> Self {
        Self::new()
    }
}

impl CornerMaskTable {
    #[must_use]
    pub fn new() -> Self {
        let mut masks = [[255u8; 256]; MAX_CORNER_RADIUS + 1];
        for (r, mask) in masks.iter_mut().enumerate().skip(1) {
            let rf = r as f32;
            let r2 = rf * rf;
            for py in 0..r {
                for px in 0..r {
                    let mut inside = 0u32;
                    for sy in 0..8 {
                        let dy = rf - (py as f32 + (sy as f32 + 0.5) / 8.0);
                        for sx in 0..8 {
                            let dx = rf - (px as f32 + (sx as f32 + 0.5) / 8.0);
                            if dx <= 0.0 || dy <= 0.0 || (dx * dx + dy * dy) <= r2 {
                                inside += 1;
                            }
                        }
                    }
                    mask[py * 16 + px] = ((inside * 255 + 32) / 64) as u8;
                }
            }
        }
        Self { masks }
    }

    #[inline]
    #[must_use]
    pub fn coverage(&self, radius: i32, w: i32, h: i32, lx: i32, ly: i32) -> u8 {
        let r = radius.clamp(0, (w.min(h) / 2).min(MAX_CORNER_RADIUS as i32)) as usize;
        if r == 0 {
            return 255;
        }
        let cx = if lx < r as i32 {
            lx as usize
        } else if lx >= w - r as i32 {
            (w - 1 - lx) as usize
        } else {
            return 255;
        };
        let cy = if ly < r as i32 {
            ly as usize
        } else if ly >= h - r as i32 {
            (h - 1 - ly) as usize
        } else {
            return 255;
        };
        self.masks[r][cy * 16 + cx]
    }
}

/// Mutable premultiplied `ARGB8888` (`[B, G, R, A]`) pixel buffer view.
pub struct Canvas<'a> {
    pub pixels: &'a mut [u8],
    pub width: i32,
    pub height: i32,
    pub corners: &'a CornerMaskTable,
}

impl<'a> Canvas<'a> {
    pub fn clear_rect(&mut self, rect: Rect, raw_premul_bgra: [u8; 4]) {
        let Some(r) = self.clip(rect) else {
            return;
        };
        for y in r.y..(r.y + r.h) {
            let row_start = ((y * self.width + r.x) * 4) as usize;
            let row_end = row_start + (r.w as usize) * 4;
            for px in self.pixels[row_start..row_end].as_chunks_mut::<4>().0 {
                *px = raw_premul_bgra;
            }
        }
    }

    pub fn draw_elevated_pill(
        &mut self,
        rect: Rect,
        radius: i32,
        fill_rgba: [u8; 4],
        specular_top_rgba: Option<[u8; 4]>,
        border_rgba: Option<[u8; 4]>,
    ) {
        let Some(clipped) = self.clip(rect) else {
            return;
        };
        let r = radius.clamp(0, (rect.w.min(rect.h) / 2).min(MAX_CORNER_RADIUS as i32));
        let h_max = (rect.h - 1).max(1);

        for py in clipped.y..(clipped.y + clipped.h) {
            let ly = py - rect.y;
            let grad_lift = 3 - (ly * 6) / h_max;
            for px in clipped.x..(clipped.x + clipped.w) {
                let lx = px - rect.x;
                let cov = self.corners.coverage(r, rect.w, rect.h, lx, ly);
                if cov == 0 {
                    continue;
                }
                let dither = BAYER_4X4[(py as usize) & 3][(px as usize) & 3];
                let delta = grad_lift as i16 + dither;
                let adj = [
                    (i16::from(fill_rgba[0]) + delta).clamp(0, 255) as u8,
                    (i16::from(fill_rgba[1]) + delta).clamp(0, 255) as u8,
                    (i16::from(fill_rgba[2]) + delta).clamp(0, 255) as u8,
                    ((u16::from(fill_rgba[3]) * u16::from(cov) + 127) / 255) as u8,
                ];
                self.blend_pixel(px, py, premul_argb8888(adj));

                if let Some(bcol) = border_rgba {
                    let is_edge = lx == 0 || lx == rect.w - 1 || ly == 0 || ly == rect.h - 1;
                    let is_corner_arc = cov < 235 && cov > 20;
                    if is_edge || is_corner_arc {
                        let ba = ((u16::from(bcol[3]) * u16::from(cov) + 127) / 255) as u8;
                        self.blend_pixel(px, py, premul_argb8888([bcol[0], bcol[1], bcol[2], ba]));
                    }
                }

                if ly == 1 && lx > r / 2 && lx < rect.w - r / 2 {
                    if let Some(scol) = specular_top_rgba {
                        self.blend_pixel(px, py, premul_argb8888(scol));
                    }
                }
            }
        }
    }

    pub fn draw_gradient_pill(
        &mut self,
        rect: Rect,
        radius: i32,
        start_rgba: [u8; 4],
        end_rgba: [u8; 4],
    ) {
        let Some(clipped) = self.clip(rect) else {
            return;
        };
        let r = radius.clamp(0, (rect.w.min(rect.h) / 2).min(MAX_CORNER_RADIUS as i32));
        let w_max = (rect.w - 1).max(1) as u32;

        for py in clipped.y..(clipped.y + clipped.h) {
            let ly = py - rect.y;
            for px in clipped.x..(clipped.x + clipped.w) {
                let lx = px - rect.x;
                let cov = self.corners.coverage(r, rect.w, rect.h, lx, ly);
                if cov == 0 {
                    continue;
                }
                let t = (lx.max(0) as u32 * 256) / w_max;
                let inv = 256 - t;
                let cr = ((u32::from(start_rgba[0]) * inv + u32::from(end_rgba[0]) * t) >> 8) as u8;
                let cg = ((u32::from(start_rgba[1]) * inv + u32::from(end_rgba[1]) * t) >> 8) as u8;
                let cb = ((u32::from(start_rgba[2]) * inv + u32::from(end_rgba[2]) * t) >> 8) as u8;
                let ca = ((u32::from(start_rgba[3]) * inv + u32::from(end_rgba[3]) * t) >> 8) as u8;
                let eff_a = ((u16::from(ca) * u16::from(cov) + 127) / 255) as u8;
                self.blend_pixel(px, py, premul_argb8888([cr, cg, cb, eff_a]));
            }
        }
    }

    pub fn draw_icon(&mut self, icon: &RgbaIcon, dst_rect: Rect) {
        let ox = dst_rect.x + (dst_rect.w - icon.width as i32) / 2;
        let oy = dst_rect.y + (dst_rect.h - icon.height as i32) / 2;
        for iy in 0..icon.height as i32 {
            let py = oy + iy;
            if py < 0 || py >= self.height {
                continue;
            }
            for ix in 0..icon.width as i32 {
                let px = ox + ix;
                if px < 0 || px >= self.width {
                    continue;
                }
                let off = ((iy as u32 * icon.width + ix as u32) * 4) as usize;
                let src = [
                    icon.premul_bgra[off],
                    icon.premul_bgra[off + 1],
                    icon.premul_bgra[off + 2],
                    icon.premul_bgra[off + 3],
                ];
                if src[3] > 0 {
                    self.blend_pixel(px, py, src);
                }
            }
        }
    }

    /// Render a built-in crisp `1.75px` geometric vector UI icon inside `rect`.
    pub fn draw_ui_glyph(&mut self, glyph: UiGlyph, rect: Rect, rgba: [u8; 4]) {
        let cx = rect.x as f32 + rect.w as f32 * 0.5;
        let cy = rect.y as f32 + rect.h as f32 * 0.5;
        let r = (rect.w.min(rect.h) as f32 * 0.36).max(3.5);
        match glyph {
            UiGlyph::KoraMark => {
                // Unified Kora heptagonal vortex emblem (`36x36` coordinate system from BrandMark)
                const OUTER: [(f32, f32); 7] = [
                    (24.51, 4.49),
                    (32.62, 14.66),
                    (29.73, 27.35),
                    (18.0, 33.0),
                    (6.27, 27.35),
                    (3.38, 14.66),
                    (11.49, 4.49),
                ];
                const INNER: [(f32, f32); 7] = [
                    (18.0, 12.4),
                    (22.38, 14.51),
                    (23.46, 19.25),
                    (20.43, 23.05),
                    (15.57, 23.05),
                    (12.54, 19.25),
                    (13.62, 14.51),
                ];
                const CTRL: [(f32, f32); 7] = [
                    (18.16, 5.9),
                    (27.56, 10.59),
                    (29.76, 20.85),
                    (23.1, 28.97),
                    (12.6, 28.83),
                    (6.17, 20.53),
                    (8.64, 10.33),
                ];
                let side = rect.w.min(rect.h).max(8) as f32;
                let ox = rect.x as f32 + (rect.w as f32 - side) * 0.5;
                let oy = rect.y as f32 + (rect.h as f32 - side) * 0.5;
                let map = |pt: (f32, f32)| -> (f32, f32) {
                    (ox + pt.0 * (side / 36.0), oy + pt.1 * (side / 36.0))
                };
                let t_outer = (2.15 * side / 36.0).max(1.1);
                let t_inner = (1.85 * side / 36.0).max(1.0);
                let t_arc = (2.05 * side / 36.0).max(1.05);
                for i in 0..7 {
                    let (ax, ay) = map(OUTER[i]);
                    let (bx, by) = map(OUTER[(i + 1) % 7]);
                    self.stroke_line(ax, ay, bx, by, t_outer, rgba);

                    let (ix, iy) = map(INNER[i]);
                    let (jx, jy) = map(INNER[(i + 1) % 7]);
                    self.stroke_line(ix, iy, jx, jy, t_inner, rgba);

                    // 4-segment quadratic Bezier spiral arc from INNER[i] via CTRL[i] to OUTER[i]
                    let p0 = map(INNER[i]);
                    let p1 = map(CTRL[i]);
                    let p2 = map(OUTER[i]);
                    let mut prev = p0;
                    for step in 1..=4 {
                        let t = step as f32 * 0.25;
                        let inv = 1.0 - t;
                        let nx = inv * inv * p0.0 + 2.0 * inv * t * p1.0 + t * t * p2.0;
                        let ny = inv * inv * p0.1 + 2.0 * inv * t * p1.1 + t * t * p2.1;
                        self.stroke_line(prev.0, prev.1, nx, ny, t_arc, rgba);
                        prev = (nx, ny);
                    }
                }
            }
            UiGlyph::Search => {
                self.stroke_circle(cx - r * 0.15, cy - r * 0.15, r * 0.62, 1.75, rgba);
                self.stroke_line(
                    cx + r * 0.30,
                    cy + r * 0.30,
                    cx + r * 0.90,
                    cy + r * 0.90,
                    1.75,
                    rgba,
                );
            }
            UiGlyph::Lock => {
                let bw = (r * 1.4).round() as i32;
                let bh = (r * 1.05).round() as i32;
                self.draw_elevated_pill(
                    Rect::new(cx as i32 - bw / 2, cy as i32 - 1, bw, bh),
                    2,
                    rgba,
                    None,
                    None,
                );
                self.stroke_circle(cx, cy - r * 0.35, r * 0.42, 1.75, rgba);
            }
            UiGlyph::Volume | UiGlyph::Muted => {
                self.stroke_line(cx - r * 0.8, cy - r * 0.25, cx - r * 0.35, cy - r * 0.25, 1.75, rgba);
                self.stroke_line(cx - r * 0.35, cy - r * 0.25, cx + r * 0.15, cy - r * 0.75, 1.75, rgba);
                self.stroke_line(cx + r * 0.15, cy - r * 0.75, cx + r * 0.15, cy + r * 0.75, 1.75, rgba);
                self.stroke_line(cx - r * 0.35, cy + r * 0.25, cx + r * 0.15, cy + r * 0.75, 1.75, rgba);
                if glyph == UiGlyph::Muted {
                    self.stroke_line(cx + r * 0.35, cy - r * 0.45, cx + r * 0.9, cy + r * 0.45, 1.75, rgba);
                    self.stroke_line(cx + r * 0.9, cy - r * 0.45, cx + r * 0.35, cy + r * 0.45, 1.75, rgba);
                } else {
                    self.stroke_line(cx + r * 0.55, cy - r * 0.4, cx + r * 0.55, cy + r * 0.4, 1.75, rgba);
                }
            }
            UiGlyph::Wifi => {
                self.stroke_circle(cx, cy + r * 0.5, 1.6, 1.75, rgba);
                self.stroke_line(cx - r * 0.55, cy, cx + r * 0.55, cy, 1.75, rgba);
                self.stroke_line(cx - r * 0.85, cy - r * 0.45, cx + r * 0.85, cy - r * 0.45, 1.75, rgba);
            }
            UiGlyph::Battery => {
                let bw = (r * 1.8).round() as i32;
                let bh = (r * 1.05).round() as i32;
                self.draw_elevated_pill(
                    Rect::new(cx as i32 - bw / 2, cy as i32 - bh / 2, bw, bh),
                    2,
                    [rgba[0], rgba[1], rgba[2], rgba[3] / 4],
                    None,
                    Some(rgba),
                );
            }
            UiGlyph::Bell => {
                self.stroke_circle(cx, cy - r * 0.1, r * 0.55, 1.75, rgba);
                self.stroke_line(cx - r * 0.75, cy + r * 0.45, cx + r * 0.75, cy + r * 0.45, 1.75, rgba);
            }
            UiGlyph::Coffee => {
                self.stroke_line(cx - r * 0.65, cy - r * 0.35, cx - r * 0.55, cy + r * 0.6, 1.75, rgba);
                self.stroke_line(cx + r * 0.45, cy - r * 0.35, cx + r * 0.35, cy + r * 0.6, 1.75, rgba);
                self.stroke_line(cx - r * 0.55, cy + r * 0.6, cx + r * 0.35, cy + r * 0.6, 1.75, rgba);
                self.stroke_line(cx - r * 0.65, cy - r * 0.35, cx + r * 0.45, cy - r * 0.35, 1.75, rgba);
            }
            UiGlyph::SparkleAi => {
                self.stroke_line(cx, cy - r * 0.9, cx, cy + r * 0.9, 1.75, rgba);
                self.stroke_line(cx - r * 0.9, cy, cx + r * 0.9, cy, 1.75, rgba);
                self.stroke_line(cx - r * 0.5, cy - r * 0.5, cx + r * 0.5, cy + r * 0.5, 1.4, rgba);
                self.stroke_line(cx + r * 0.5, cy - r * 0.5, cx - r * 0.5, cy + r * 0.5, 1.4, rgba);
            }
            UiGlyph::Clipboard => {
                let bw = (r * 1.4).round() as i32;
                let bh = (r * 1.7).round() as i32;
                self.draw_elevated_pill(
                    Rect::new(cx as i32 - bw / 2, cy as i32 - bh / 2, bw, bh),
                    2,
                    [rgba[0], rgba[1], rgba[2], rgba[3] / 5],
                    None,
                    Some(rgba),
                );
            }
            UiGlyph::Power => {
                self.stroke_circle(cx, cy + r * 0.1, r * 0.65, 1.75, rgba);
                self.stroke_line(cx, cy - r * 0.85, cx, cy + r * 0.05, 1.75, rgba);
            }
            UiGlyph::Close => {
                self.stroke_line(cx - r * 0.6, cy - r * 0.6, cx + r * 0.6, cy + r * 0.6, 1.75, rgba);
                self.stroke_line(cx + r * 0.6, cy - r * 0.6, cx - r * 0.6, cy + r * 0.6, 1.75, rgba);
            }
        }
    }

    pub fn stroke_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, thickness: f32, rgba: [u8; 4]) {
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len2 = (dx * dx + dy * dy).max(1e-4);
        let half_t = (thickness * 0.5).max(0.5);
        let min_x = (x0.min(x1) - half_t - 1.0).floor() as i32;
        let max_x = (x0.max(x1) + half_t + 1.0).ceil() as i32;
        let min_y = (y0.min(y1) - half_t - 1.0).floor() as i32;
        let max_y = (y0.max(y1) + half_t + 1.0).ceil() as i32;

        for py in min_y.max(0)..=max_y.min(self.height - 1) {
            for px in min_x.max(0)..=max_x.min(self.width - 1) {
                let t = (((px as f32 - x0) * dx + (py as f32 - y0) * dy) / len2).clamp(0.0, 1.0);
                let proj_x = x0 + t * dx;
                let proj_y = y0 + t * dy;
                let dist = ((px as f32 - proj_x).hypot(py as f32 - proj_y) - half_t).max(0.0);
                if dist < 1.0 {
                    let cov = ((1.0 - dist) * f32::from(rgba[3])).round() as u8;
                    if cov > 0 {
                        self.blend_pixel(px, py, premul_argb8888([rgba[0], rgba[1], rgba[2], cov]));
                    }
                }
            }
        }
    }

    pub fn stroke_circle(&mut self, cx: f32, cy: f32, radius: f32, thickness: f32, rgba: [u8; 4]) {
        let half_t = (thickness * 0.5).max(0.5);
        let min_x = (cx - radius - half_t - 1.0).floor() as i32;
        let max_x = (cx + radius + half_t + 1.0).ceil() as i32;
        let min_y = (cy - radius - half_t - 1.0).floor() as i32;
        let max_y = (cy + radius + half_t + 1.0).ceil() as i32;

        for py in min_y.max(0)..=max_y.min(self.height - 1) {
            for px in min_x.max(0)..=max_x.min(self.width - 1) {
                let d = ((px as f32 - cx).hypot(py as f32 - cy) - radius).abs();
                let edge = (d - half_t).max(0.0);
                if edge < 1.0 {
                    let cov = ((1.0 - edge) * f32::from(rgba[3])).round() as u8;
                    if cov > 0 {
                        self.blend_pixel(px, py, premul_argb8888([rgba[0], rgba[1], rgba[2], cov]));
                    }
                }
            }
        }
    }

    /// Render single-line text clipped to `max_width` with a smooth **`14px` right-edge Alpha fade**.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_faded(
        &mut self,
        atlas: &mut GlyphAtlas,
        text: &str,
        x: i32,
        baseline_y: i32,
        max_width: i32,
        font_px: f32,
        rgba: [u8; 4],
    ) -> i32 {
        if max_width <= 0 || text.is_empty() {
            return 0;
        }
        let total_w = atlas.measure_text(text, font_px);
        let needs_fade = total_w > max_width && max_width > 20;
        let fade_start_x = x + max_width - 14;
        let clip_right = x + max_width;

        let mut pen_x = x;
        for ch in text.chars() {
            if pen_x >= clip_right {
                break;
            }
            let (g, alpha_buf) = atlas.glyph_with_alpha(ch, font_px);
            if g.width > 0 && g.height > 0 && !alpha_buf.is_empty() {
                let gx0 = pen_x + i32::from(g.left);
                let gy0 = baseline_y - i32::from(g.top);
                for row in 0..i32::from(g.height) {
                    let py = gy0 + row;
                    if py < 0 || py >= self.height {
                        continue;
                    }
                    for col in 0..i32::from(g.width) {
                        let px = gx0 + col;
                        if px < 0 || px >= self.width || px >= clip_right {
                            continue;
                        }
                        let mut ga = alpha_buf[(row as usize) * usize::from(g.width) + col as usize];
                        if ga == 0 {
                            continue;
                        }
                        if needs_fade && px > fade_start_x {
                            let rem = (clip_right - px).clamp(0, 14) as u16;
                            ga = ((u16::from(ga) * rem) / 14) as u8;
                            if ga == 0 {
                                continue;
                            }
                        }
                        let eff_a = ((u16::from(rgba[3]) * u16::from(ga) + 127) / 255) as u8;
                        self.blend_pixel(
                            px,
                            py,
                            premul_argb8888([rgba[0], rgba[1], rgba[2], eff_a]),
                        );
                    }
                }
            }
            pen_x += i32::from(g.advance);
        }
        total_w.min(max_width)
    }

    pub fn draw_progress_ring(
        &mut self,
        cx: i32,
        cy: i32,
        radius: i32,
        progress: f32,
        track_rgba: [u8; 4],
        accent_rgba: [u8; 4],
    ) {
        let r_out = radius.max(4) as f32;
        let r_in = (r_out - 2.0).max(1.5);
        let prog_angle = progress.clamp(0.0, 1.0) * std::f32::consts::TAU;

        for py in (cy - radius - 1)..=(cy + radius + 1) {
            for px in (cx - radius - 1)..=(cx + radius + 1) {
                if px < 0 || px >= self.width || py < 0 || py >= self.height {
                    continue;
                }
                let dx = px as f32 - cx as f32;
                let dy = py as f32 - cy as f32;
                let dist = (dx * dx + dy * dy).sqrt();
                if dist >= r_in && dist <= r_out {
                    let ang = dx.atan2(-dy).rem_euclid(std::f32::consts::TAU);
                    let col = if ang <= prog_angle {
                        accent_rgba
                    } else {
                        track_rgba
                    };
                    self.blend_pixel(px, py, premul_argb8888(col));
                }
            }
        }
    }

    pub fn draw_sparkline(&mut self, rect: Rect, samples: &[f32], rgba: [u8; 4]) {
        if samples.is_empty() || rect.w < 4 || rect.h < 4 {
            return;
        }
        let n = samples.len();
        let step_x = (rect.w as f32 / n.max(1) as f32).max(1.0);
        for (i, &pct) in samples.iter().enumerate() {
            let bar_h = ((pct.clamp(0.0, 100.0) / 100.0) * rect.h as f32).round() as i32;
            let bar_h = bar_h.clamp(1, rect.h);
            let x0 = rect.x + (i as f32 * step_x).round() as i32;
            let w = (step_x.ceil() as i32 - 1).max(1);
            let y0 = rect.y + rect.h - bar_h;
            self.draw_elevated_pill(Rect::new(x0, y0, w, bar_h), 1, rgba, None, None);
        }
    }

    #[inline]
    fn blend_pixel(&mut self, x: i32, y: i32, src_premul_bgra: [u8; 4]) {
        let sa = src_premul_bgra[3];
        if sa == 0 {
            return;
        }
        let idx = ((y * self.width + x) * 4) as usize;
        if sa == 255 {
            self.pixels[idx..idx + 4].copy_from_slice(&src_premul_bgra);
            return;
        }
        let inv_a = 255u16 - u16::from(sa);
        self.pixels[idx] = src_premul_bgra[0]
            .saturating_add(((u16::from(self.pixels[idx]) * inv_a + 127) / 255) as u8);
        self.pixels[idx + 1] = src_premul_bgra[1]
            .saturating_add(((u16::from(self.pixels[idx + 1]) * inv_a + 127) / 255) as u8);
        self.pixels[idx + 2] = src_premul_bgra[2]
            .saturating_add(((u16::from(self.pixels[idx + 2]) * inv_a + 127) / 255) as u8);
        self.pixels[idx + 3] = src_premul_bgra[3]
            .saturating_add(((u16::from(self.pixels[idx + 3]) * inv_a + 127) / 255) as u8);
    }

    fn clip(&self, r: Rect) -> Option<Rect> {
        let x0 = r.x.clamp(0, self.width);
        let y0 = r.y.clamp(0, self.height);
        let x1 = r.right().clamp(0, self.width);
        let y1 = r.bottom().clamp(0, self.height);
        if x1 > x0 && y1 > y0 {
            Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supersampled_corner_mask_and_vector_glyph_render_cleanly() {
        let table = CornerMaskTable::new();
        assert_eq!(table.coverage(12, 100, 36, 0, 0), 0);
        assert_eq!(table.coverage(12, 100, 36, 50, 18), 255);

        let mut buf = vec![0u8; 32 * 32 * 4];
        let mut c = Canvas {
            pixels: &mut buf,
            width: 32,
            height: 32,
            corners: &table,
        };
        c.draw_ui_glyph(UiGlyph::SparkleAi, Rect::new(4, 4, 24, 24), [56, 189, 248, 255]);
        c.draw_ui_glyph(UiGlyph::KoraMark, Rect::new(2, 2, 28, 28), [99, 102, 241, 255]);
        assert!(buf.iter().any(|&b| b > 0));
    }
}
