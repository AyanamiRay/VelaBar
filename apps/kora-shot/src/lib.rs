//! KoraShot (`kora-shot` / `kshot`) — Pure-Wayland screenshot, annotation, pin, and
//! zero-disk `memfd` -> `KoraAI` handoff utility (`0 MiB` resident after exit).
//!
//! Security & Reliability highlights:
//! - Strictly refuses capture whenever `BusMessage::StateSnapshot { sensitive_modal_active: true }`
//!   (`KoraPolkit` / `KoraLock` visible).
//! - Always PNG-compresses raw RGBA captures before handing off to `KoraClip` so 4K captures
//!   never blow through `KoraClip`'s `8 MiB` RAM cap!
//! - Uses `kora_sys::create_sealed_memfd` for zero-disk `A`-key handoff to `KoraAI`.

#![forbid(unsafe_code)]

pub mod cli;
pub mod capture;

use std::path::Path;

use anyhow::{bail, Context, Result};
use kora_draw::Rect;
use kora_ipc::{BusMessage, KoraBusClient};
use kora_wl::{logical_to_physical, CompositorCapabilities, CompositorKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureBackend {
    KwinScreenShot2,
    XdgPortalScreenshot,
    WlrootsScreencopy,
}

/// Select the optimal Wayland screenshot backend for the active compositor.
#[must_use]
pub fn select_capture_backend(caps: &CompositorCapabilities) -> CaptureBackend {
    match caps.detected_kind() {
        CompositorKind::KwinPlasma6 => CaptureBackend::KwinScreenShot2,
        CompositorKind::Wlroots => CaptureBackend::WlrootsScreencopy,
        _ => CaptureBackend::XdgPortalScreenshot,
    }
}

/// Align a logical selection rectangle onto exact 1:1 physical HiDPI pixels (`scale_120`).
#[must_use]
pub fn align_physical_region(logical: Rect, scale_120: u32) -> Rect {
    Rect::new(
        logical_to_physical(logical.x.max(0), scale_120),
        logical_to_physical(logical.y.max(0), scale_120),
        logical_to_physical(logical.w.max(1), scale_120),
        logical_to_physical(logical.h.max(1), scale_120),
    )
}

/// Query Kora IPC bus and refuse screenshot capture when a Polkit or Lock modal is active.
pub fn ensure_capture_allowed(client: &KoraBusClient) -> Result<()> {
    if let Ok(env) = client.send(BusMessage::SyncSnapshot) {
        if let BusMessage::StateSnapshot {
            sensitive_modal_active: true,
            ..
        } = env.message
        {
            bail!("screenshot blocked: sensitive authentication or lock surface is active");
        }
    }
    Ok(())
}

/// Non-destructive annotation primitive drawn onto captured RGBA image buffers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Annotation {
    Rect { rect: Rect, color: [u8; 4], stroke: i32 },
    Highlight { rect: Rect, color: [u8; 4] },
    Mosaic { rect: Rect, block_size: u32 },
}

/// In-memory RGBA8888 screenshot buffer with annotation and PNG compression helpers.
#[derive(Debug, Clone)]
pub struct CaptureImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl CaptureImage {
    #[must_use]
    pub fn solid(width: u32, height: u32, rgba_px: [u8; 4]) -> Self {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            rgba.extend_from_slice(&rgba_px);
        }
        Self { width, height, rgba }
    }

    /// Apply rectangle, translucent highlighter, or privacy pixel-mosaic annotation.
    pub fn apply_annotation(&mut self, ann: &Annotation) {
        match ann {
            Annotation::Rect { rect, color, stroke } => {
                let st = (*stroke).clamp(1, 16);
                let x0 = rect.x.clamp(0, self.width as i32);
                let y0 = rect.y.clamp(0, self.height as i32);
                let x1 = rect.right().clamp(0, self.width as i32);
                let y1 = rect.bottom().clamp(0, self.height as i32);
                for y in y0..y1 {
                    for x in x0..x1 {
                        if x - x0 < st || x1 - 1 - x < st || y - y0 < st || y1 - 1 - y < st {
                            self.set_px(x as u32, y as u32, *color);
                        }
                    }
                }
            }
            Annotation::Highlight { rect, color } => {
                let x0 = rect.x.clamp(0, self.width as i32);
                let y0 = rect.y.clamp(0, self.height as i32);
                let x1 = rect.right().clamp(0, self.width as i32);
                let y1 = rect.bottom().clamp(0, self.height as i32);
                let alpha = u16::from(color[3].min(140));
                let inv = 255 - alpha;
                for y in y0..y1 {
                    for x in x0..x1 {
                        let off = ((y as u32 * self.width + x as u32) * 4) as usize;
                        self.rgba[off] = ((u16::from(self.rgba[off]) * inv + u16::from(color[0]) * alpha) / 255) as u8;
                        self.rgba[off + 1] = ((u16::from(self.rgba[off + 1]) * inv + u16::from(color[1]) * alpha) / 255) as u8;
                        self.rgba[off + 2] = ((u16::from(self.rgba[off + 2]) * inv + u16::from(color[2]) * alpha) / 255) as u8;
                    }
                }
            }
            Annotation::Mosaic { rect, block_size } => {
                let bs = (*block_size).clamp(4, 48) as i32;
                let x0 = rect.x.clamp(0, self.width as i32);
                let y0 = rect.y.clamp(0, self.height as i32);
                let x1 = rect.right().clamp(0, self.width as i32);
                let y1 = rect.bottom().clamp(0, self.height as i32);
                let mut by = y0;
                while by < y1 {
                    let mut bx = x0;
                    while bx < x1 {
                        let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
                        for y in by..(by + bs).min(y1) {
                            for x in bx..(bx + bs).min(x1) {
                                let off = ((y as u32 * self.width + x as u32) * 4) as usize;
                                r += u32::from(self.rgba[off]);
                                g += u32::from(self.rgba[off + 1]);
                                b += u32::from(self.rgba[off + 2]);
                                n += 1;
                            }
                        }
                        if let Some(avg_r) = r.checked_div(n) {
                            let avg = [
                                avg_r as u8,
                                (g / n) as u8,
                                (b / n) as u8,
                                255,
                            ];
                            for y in by..(by + bs).min(y1) {
                                for x in bx..(bx + bs).min(x1) {
                                    self.set_px(x as u32, y as u32, avg);
                                }
                            }
                        }
                        bx += bs;
                    }
                    by += bs;
                }
            }
        }
    }

    fn set_px(&mut self, x: u32, y: u32, c: [u8; 4]) {
        let off = ((y * self.width + x) * 4) as usize;
        if off + 4 <= self.rgba.len() {
            self.rgba[off..off + 4].copy_from_slice(&c);
        }
    }

    /// Encode capture to compressed PNG bytes BEFORE handing off to `KoraClip` or `KoraAI` `memfd`!
    pub fn encode_png_bytes(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, self.width, self.height);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().context("writing PNG header")?;
            writer.write_image_data(&self.rgba).context("encoding PNG pixels")?;
        }
        Ok(out)
    }

    pub fn save_png(&self, path: &Path) -> Result<()> {
        let bytes = self.encode_png_bytes()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, bytes)?;
        Ok(())
    }

    /// Zero-disk sealed `memfd` staging for instant `A`-key handoff into `KoraAI` vision.
    #[cfg(target_os = "linux")]
    pub fn to_sealed_png_memfd(&self) -> Result<std::fs::File> {
        let png = self.encode_png_bytes()?;
        let name = std::ffi::CString::new("kora-shot-ai.png")?;
        Ok(kora_sys::create_sealed_memfd(&name, &png)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_annotations_and_png_compression_shrink_raw_buffer() {
        let mut img = CaptureImage::solid(128, 128, [30, 41, 59, 255]);
        img.apply_annotation(&Annotation::Rect {
            rect: Rect::new(10, 10, 60, 40),
            color: [56, 189, 248, 255],
            stroke: 2,
        });
        img.apply_annotation(&Annotation::Mosaic {
            rect: Rect::new(20, 20, 32, 32),
            block_size: 8,
        });
        let png_bytes = img.encode_png_bytes().unwrap();
        assert!(png_bytes.starts_with(b"\x89PNG"));
        assert!(png_bytes.len() < img.rgba.len() / 4);
    }
}
