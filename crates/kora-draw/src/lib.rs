//! Shared zero-`tiny-skia` software rendering engine for the Kora Desktop Ecosystem:
//! - Versioned `font_paths.cache` with TTC `face_index` Simplified Chinese (`SC`) pinning
//! - Fixed `256 KiB` resident `swash` alpha `GlyphAtlas` + Gamma-1.8 LUT + tabular figures
//! - Atomic `rename(2)` `icons.atlas` read-only `mmap` sharing + PNG/SVG rasterizer + Identicons
//! - Premultiplied `ARGB8888` `Canvas` with 256 B (`16×16`) 8× supersampled corner masks,
//!   `1.5%` 4×4 Bayer anti-banding dither, `14px` text fade, Cell Pitch Snapping, and
//!   built-in `1.75px` crisp geometric vector icons.

#![forbid(unsafe_code)]

pub mod canvas;
pub mod font_cache;
pub mod glyph_atlas;
pub mod icon_atlas;

/// Axis-aligned integer rectangle in physical or logical pixel coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    #[must_use]
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    #[must_use]
    pub const fn right(self) -> i32 {
        self.x + self.w
    }

    #[must_use]
    pub const fn bottom(self) -> i32 {
        self.y + self.h
    }

    #[must_use]
    pub const fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
}

/// Cell Pitch Snapping for fractional HiDPI displays (`125%`, `150%`, `175%`):
/// converts a logical font metric into an integer physical cell `(width, height)` in pixels
/// so terminal grids and pixel-aligned UI lines never exhibit sub-pixel moiré or gaps.
#[must_use]
pub fn snap_cell_pitch(logical_w: f32, logical_h: f32, scale_120: u32) -> (u32, u32) {
    let scale = (scale_120.max(60) as f32) / 120.0;
    let phys_w = (logical_w * scale).round().max(4.0) as u32;
    let phys_h = (logical_h * scale).round().max(8.0) as u32;
    (phys_w, phys_h)
}
