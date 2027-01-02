//! Fixed `256 KiB` resident single-channel Alpha glyph slab powered directly by `swash`
//! + 256-byte Gamma-1.8 LUT + tabular figures (`'0'..='9'`).

use std::collections::HashMap;

use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::Format;
use swash::FontDataRef;

use crate::font_cache::MappedFontSet;

pub const GLYPH_SLAB_BYTES: usize = 256 * 1024;
pub const MAX_GLYPH_ENTRIES: usize = 512;

/// Precomputed 256-byte Gamma-1.8 + subtle stem-darkening lookup table (`LUT[alpha]`).
pub static GAMMA_18_LUT: [u8; 256] = build_gamma_18_lut();

const fn build_gamma_18_lut() -> [u8; 256] {
    let mut lut = [0u8; 256];
    let mut i = 1usize;
    while i < 256 {
        let x_q16 = (i * 65535) / 255;
        let sq = isqrt_u32((x_q16 * 65535) as u32) as usize;
        let blended = (sq * 3 + x_q16) / 4;
        let out = (blended * 255 + 32767) / 65535;
        lut[i] = if out > 255 { 255 } else { out as u8 };
        i += 1;
    }
    lut
}

const fn isqrt_u32(n: u32) -> u32 {
    if n < 2 {
        return n;
    }
    let mut x = n;
    let mut y = x.div_ceil(2);
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphKey {
    ch: char,
    px_tenths: u16,
}

#[derive(Debug, Clone, Copy)]
pub struct CachedGlyph {
    pub offset: u32,
    pub width: u16,
    pub height: u16,
    pub left: i16,
    pub top: i16,
    pub advance: u16,
}

/// Pure-`swash` glyph cache with fixed `256 KiB` resident alpha slab.
pub struct GlyphAtlas {
    fonts: MappedFontSet,
    scale_ctx: ScaleContext,
    slab: Vec<u8>,
    write_cursor: usize,
    generation: u32,
    map: HashMap<GlyphKey, (u32, CachedGlyph)>,
    digit_advance_cache: HashMap<u16, u16>,
    active_px_tenths: u16,
}

impl GlyphAtlas {
    #[must_use]
    pub fn new(fonts: MappedFontSet) -> Self {
        Self {
            fonts,
            scale_ctx: ScaleContext::new(),
            slab: vec![0u8; GLYPH_SLAB_BYTES],
            write_cursor: 0,
            generation: 0,
            map: HashMap::with_capacity(MAX_GLYPH_ENTRIES),
            digit_advance_cache: HashMap::with_capacity(8),
            active_px_tenths: 0,
        }
    }

    pub fn reload_fonts(&mut self, fonts: MappedFontSet) {
        self.fonts = fonts;
        self.clear();
    }

    pub fn set_active_font_px(&mut self, font_px: f32) {
        let tenths = (font_px.clamp(8.0, 64.0) * 10.0).round() as u16;
        if self.active_px_tenths != 0
            && self.active_px_tenths != tenths
            && self.map.len() > MAX_GLYPH_ENTRIES / 2
        {
            self.clear();
        }
        self.active_px_tenths = tenths;
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.digit_advance_cache.clear();
        self.write_cursor = 0;
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn measure_text(&mut self, text: &str, font_px: f32) -> i32 {
        let tenths = (font_px.clamp(8.0, 64.0) * 10.0).round() as u16;
        let tabular_adv = self.tabular_digit_advance(tenths);
        let mut width = 0i32;
        for ch in text.chars() {
            if ch.is_ascii_digit() {
                width += i32::from(tabular_adv);
            } else {
                let g = self.get_or_rasterize(ch, tenths);
                width += i32::from(g.advance);
            }
        }
        width
    }

    pub fn glyph_with_alpha(&mut self, ch: char, font_px: f32) -> (CachedGlyph, &[u8]) {
        let tenths = (font_px.clamp(8.0, 64.0) * 10.0).round() as u16;
        let tab_adv = if ch.is_ascii_digit() {
            Some(self.tabular_digit_advance(tenths))
        } else {
            None
        };
        let mut g = self.get_or_rasterize(ch, tenths);
        if let Some(adv) = tab_adv {
            let diff = i32::from(adv) - i32::from(g.advance);
            g.left = g.left.saturating_add((diff / 2) as i16);
            g.advance = adv;
        }
        let start = g.offset as usize;
        let len = usize::from(g.width) * usize::from(g.height);
        let slice = if start + len <= self.slab.len() {
            &self.slab[start..start + len]
        } else {
            &[]
        };
        (g, slice)
    }

    fn tabular_digit_advance(&mut self, px_tenths: u16) -> u16 {
        if let Some(&adv) = self.digit_advance_cache.get(&px_tenths) {
            return adv;
        }
        let mut max_adv = ((u32::from(px_tenths) * 6 + 50) / 100).max(6) as u16;
        for d in '0'..='9' {
            let g = self.get_or_rasterize(d, px_tenths);
            max_adv = max_adv.max(g.advance);
        }
        self.digit_advance_cache.insert(px_tenths, max_adv);
        max_adv
    }

    fn get_or_rasterize(&mut self, ch: char, px_tenths: u16) -> CachedGlyph {
        let key = GlyphKey { ch, px_tenths };
        if let Some(&(gen_id, glyph)) = self.map.get(&key) {
            if gen_id == self.generation {
                return glyph;
            }
        }

        if self.map.len() >= MAX_GLYPH_ENTRIES {
            self.clear();
        }

        let font_px = f32::from(px_tenths) / 10.0;
        let glyph = self
            .rasterize_swash(ch, font_px)
            .unwrap_or_else(|| self.rasterize_builtin_fallback(ch, font_px));
        self.map.insert(key, (self.generation, glyph));
        glyph
    }

    fn rasterize_swash(&mut self, ch: char, font_px: f32) -> Option<CachedGlyph> {
        let mut rendered = None;
        for slot_idx in 0..3 {
            let cand = match slot_idx {
                0 => self.fonts.primary.as_ref(),
                1 => self.fonts.cjk.as_ref(),
                _ => self.fonts.symbol.as_ref(),
            };
            let Some(cand) = cand else {
                continue;
            };
            let data = FontDataRef::new(cand.0.as_bytes())?;
            let font = data.get(cand.1 as usize)?;
            let gid = font.charmap().map(ch);
            if gid == 0 {
                continue;
            }

            let metrics = font.glyph_metrics(&[]).scale(font_px);
            let adv = metrics.advance_width(gid).round().max(1.0) as u16;

            let mut scaler = self.scale_ctx.builder(font).size(font_px).hint(true).build();
            let image = Render::new(&[
                Source::ColorOutline(0),
                Source::ColorBitmap(StrikeWith::BestFit),
                Source::Outline,
            ])
            .format(Format::Alpha)
            .render(&mut scaler, gid);

            rendered = Some((adv, image));
            break;
        }

        let (adv, image) = rendered?;
        let Some(img) = image else {
            return Some(CachedGlyph {
                offset: 0,
                width: 0,
                height: 0,
                left: 0,
                top: 0,
                advance: adv,
            });
        };

        let w = img.placement.width.min(128) as usize;
        let h = img.placement.height.min(128) as usize;
        let needed = w * h;
        if needed == 0 || needed > GLYPH_SLAB_BYTES / 2 {
            return Some(CachedGlyph {
                offset: 0,
                width: 0,
                height: 0,
                left: img.placement.left as i16,
                top: img.placement.top as i16,
                advance: adv,
            });
        }

        let offset = self.alloc_slab(needed);
        for (dst, &src_a) in self.slab[offset..offset + needed]
            .iter_mut()
            .zip(img.data.iter())
        {
            *dst = GAMMA_18_LUT[usize::from(src_a)];
        }

        Some(CachedGlyph {
            offset: offset as u32,
            width: w as u16,
            height: h as u16,
            left: img.placement.left as i16,
            top: img.placement.top as i16,
            advance: adv,
        })
    }

    fn rasterize_builtin_fallback(&mut self, ch: char, font_px: f32) -> CachedGlyph {
        let adv = (if ch.is_ascii() {
            font_px * 0.58
        } else {
            font_px
        })
        .round()
        .max(5.0) as u16;
        if ch.is_whitespace() {
            return CachedGlyph {
                offset: 0,
                width: 0,
                height: 0,
                left: 0,
                top: 0,
                advance: adv,
            };
        }
        let w = (usize::from(adv).saturating_sub(2)).clamp(3, 24);
        let h = ((font_px * 0.72).round() as usize).clamp(5, 28);
        let needed = w * h;
        let offset = self.alloc_slab(needed);
        let slice = &mut self.slab[offset..offset + needed];
        slice.fill(0);
        let pattern = ch as u32;
        for y in 0..h {
            for x in 0..w {
                let border = y == 0 || y == h - 1 || x == 0 || x == w - 1;
                let inner = ((pattern >> ((x + y) % 7)) & 1) == 1;
                if border || inner {
                    slice[y * w + x] = 210;
                }
            }
        }
        CachedGlyph {
            offset: offset as u32,
            width: w as u16,
            height: h as u16,
            left: 1,
            top: h as i16,
            advance: adv,
        }
    }

    fn alloc_slab(&mut self, needed: usize) -> usize {
        if self.write_cursor + needed > self.slab.len() {
            self.map.clear();
            self.write_cursor = 0;
            self.generation = self.generation.wrapping_add(1);
        }
        let off = self.write_cursor;
        self.write_cursor += needed;
        off
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gamma_18_lut_preserves_endpoints_and_boosts_midtones() {
        assert_eq!(GAMMA_18_LUT[0], 0);
        assert_eq!(GAMMA_18_LUT[255], 255);
        assert!(GAMMA_18_LUT[128] > 150);
    }

    #[test]
    fn tabular_digits_have_identical_advance_width() {
        let mut atlas = GlyphAtlas::new(MappedFontSet::empty());
        assert_eq!(atlas.measure_text("11:11", 14.0), atlas.measure_text("88:88", 14.0));
    }
}
