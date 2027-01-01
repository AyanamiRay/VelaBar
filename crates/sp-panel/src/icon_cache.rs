//! Bounded LRU icon cache + fast premultiplied-RGBA downsampler.
//!
//! Prevents unbounded icon memory growth:
//! - Every decoded PNG or `_NET_WM_ICON` is immediately downsampled to `<= 32x32`
//!   (<= 4 KiB per icon instead of up to 1 MiB for raw 512x512 app icons).
//! - Icons are shared via `Arc<RgbaIcon>` (zero per-frame pixel cloning).
//! - Cache is strictly bounded (default 128 entries) with LRU eviction.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use sp_core::desktop_entry;

/// Maximum pixel dimension kept in RAM for any cached panel/launcher icon.
pub const MAX_ICON_DIM: u32 = 32;

/// Decoded premultiplied RGBA8 icon bitmap ready for `tiny_skia::PixmapRef`.
#[derive(Debug, Clone)]
pub struct RgbaIcon {
    pub width: u32,
    pub height: u32,
    pub premul_rgba: Vec<u8>,
}

impl RgbaIcon {
    /// Construct an icon from premultiplied RGBA bytes, downsampling immediately if
    /// larger than `max_dim` on either axis.
    #[must_use]
    pub fn from_premul_downsampled(
        width: u32,
        height: u32,
        premul_rgba: Vec<u8>,
        max_dim: u32,
    ) -> Option<Self> {
        let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        if width == 0 || height == 0 || premul_rgba.len() != expected {
            return None;
        }
        if width <= max_dim && height <= max_dim {
            return Some(Self {
                width,
                height,
                premul_rgba,
            });
        }
        let scale = (max_dim as f32 / width.max(height) as f32).min(1.0);
        let dst_w = ((width as f32 * scale).round() as u32).max(1);
        let dst_h = ((height as f32 * scale).round() as u32).max(1);
        let scaled = downsample_box(&premul_rgba, width, height, dst_w, dst_h);
        Some(Self {
            width: dst_w,
            height: dst_h,
            premul_rgba: scaled,
        })
    }
}

/// Area-averaging box downsampler for premultiplied RGBA8 images (crisp, zero deps).
fn downsample_box(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut dst = vec![0u8; (dw * dh * 4) as usize];
    let x_ratio = sw as f32 / dw as f32;
    let y_ratio = sh as f32 / dh as f32;

    for dy in 0..dh {
        let sy0 = ((dy as f32 * y_ratio).floor() as u32).min(sh - 1);
        let sy1 = (((dy + 1) as f32 * y_ratio).ceil() as u32).clamp(sy0 + 1, sh);
        for dx in 0..dw {
            let sx0 = ((dx as f32 * x_ratio).floor() as u32).min(sw - 1);
            let sx1 = (((dx + 1) as f32 * x_ratio).ceil() as u32).clamp(sx0 + 1, sw);

            let mut r = 0u32;
            let mut g = 0u32;
            let mut b = 0u32;
            let mut a = 0u32;
            let mut count = 0u32;

            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let off = ((sy * sw + sx) * 4) as usize;
                    r += u32::from(src[off]);
                    g += u32::from(src[off + 1]);
                    b += u32::from(src[off + 2]);
                    a += u32::from(src[off + 3]);
                    count += 1;
                }
            }

            let count = count.max(1);
            let doff = ((dy * dw + dx) * 4) as usize;
            dst[doff] = ((r + count / 2) / count) as u8;
            dst[doff + 1] = ((g + count / 2) / count) as u8;
            dst[doff + 2] = ((b + count / 2) / count) as u8;
            dst[doff + 3] = ((a + count / 2) / count) as u8;
        }
    }
    dst
}

/// Decode a PNG file on disk into a downsampled `Arc<RgbaIcon>`.
#[must_use]
pub fn decode_png_icon(path: &Path, max_dim: u32) -> Option<Arc<RgbaIcon>> {
    let file = std::fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(file);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let w = info.width;
    let h = info.height;
    let mut premul_rgba = Vec::with_capacity((w as usize).saturating_mul(h as usize).saturating_mul(4));

    match info.color_type {
        png::ColorType::Rgba => {
            for px in bytes.as_chunks::<4>().0 {
                let a = u16::from(px[3]);
                premul_rgba.push(((u16::from(px[0]) * a + 127) / 255) as u8);
                premul_rgba.push(((u16::from(px[1]) * a + 127) / 255) as u8);
                premul_rgba.push(((u16::from(px[2]) * a + 127) / 255) as u8);
                premul_rgba.push(px[3]);
            }
        }
        png::ColorType::Rgb => {
            for px in bytes.as_chunks::<3>().0 {
                premul_rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for px in bytes.as_chunks::<2>().0 {
                let a = u16::from(px[1]);
                let v = ((u16::from(px[0]) * a + 127) / 255) as u8;
                premul_rgba.extend_from_slice(&[v, v, v, px[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in bytes {
                premul_rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        _ => return None,
    }

    RgbaIcon::from_premul_downsampled(w, h, premul_rgba, max_dim).map(Arc::new)
}

/// Bounded LRU cache of desktop app icons (`icon_name -> Option<Arc<RgbaIcon>>`).
#[derive(Debug)]
pub struct IconLruCache {
    capacity: usize,
    entries: VecDeque<(String, Option<Arc<RgbaIcon>>)>,
}

impl IconLruCache {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(8),
            entries: VecDeque::with_capacity(capacity.max(8)),
        }
    }

    /// Look up `icon_name`, promoting it to most-recently-used; on miss, resolves & decodes it.
    pub fn get_or_load(&mut self, icon_name: &str) -> Option<Arc<RgbaIcon>> {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == icon_name) {
            if let Some(item) = self.entries.remove(pos) {
                let val = item.1.clone();
                self.entries.push_front(item);
                return val;
            }
        }

        let loaded = desktop_entry::resolve_icon_png(icon_name)
            .and_then(|p| decode_png_icon(&p, MAX_ICON_DIM));
        self.insert(icon_name.to_string(), loaded.clone());
        loaded
    }

    pub fn insert(&mut self, key: String, val: Option<Arc<RgbaIcon>>) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries.remove(pos);
        }
        if self.entries.len() >= self.capacity {
            self.entries.pop_back();
        }
        self.entries.push_front((key, val));
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downsamples_large_icon_to_bounded_memory() {
        let raw = vec![200u8; 256 * 256 * 4];
        let icon = RgbaIcon::from_premul_downsampled(256, 256, raw, 32).unwrap();
        assert_eq!(icon.width, 32);
        assert_eq!(icon.height, 32);
        assert_eq!(icon.premul_rgba.len(), 32 * 32 * 4);
    }

    #[test]
    fn lru_evicts_oldest_entries_beyond_capacity() {
        let mut cache = IconLruCache::new(8);
        for i in 0..12 {
            cache.insert(format!("app-{i}"), None);
        }
        assert_eq!(cache.len(), 8);
        // Oldest 0..4 evicted; newest 4..12 remain
        assert!(cache.entries.iter().all(|(k, _)| !k.ends_with("-0")));
        assert!(cache.entries.iter().any(|(k, _)| k == "app-11"));
    }
}
