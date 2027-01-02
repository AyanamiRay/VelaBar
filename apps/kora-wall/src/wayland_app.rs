//! Live multi-output `Background` `zwlr_layer_shell_v1` wallpaper presenter for `KoraWall`
//! (`0 Hz` after commit, PNG + JPEG decoding, aspect-preserving `Cover` crop + Bilinear filter).

use std::path::{Path, PathBuf};
use std::time::Duration;

use kora_draw::canvas::CornerMaskTable;
use kora_draw::Rect;
use kora_wl::{ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole, WaylandSurfaceApp};

pub struct KoraWallWaylandApp {
    wallpaper_path: PathBuf,
    drawn: bool,
    corners: CornerMaskTable,
}

impl KoraWallWaylandApp {
    #[must_use]
    pub fn new(wallpaper_path: PathBuf) -> Self {
        Self {
            wallpaper_path,
            drawn: false,
            corners: CornerMaskTable::new(),
        }
    }

    #[must_use]
    pub fn surface_role() -> SurfaceRole {
        SurfaceRole::BackgroundAllOutputs {
            namespace: "kora-wall".into(),
        }
    }
}

struct DecodedRgb {
    width: u32,
    height: u32,
    bpp: usize,
    data: Vec<u8>,
}

fn decode_wallpaper_image(path: &Path) -> Option<DecodedRgb> {
    let raw = std::fs::read(path).ok()?;
    if raw.len() >= 8 && &raw[0..8] == b"\x89PNG\r\n\x1a\n" {
        let mut dec = png::Decoder::new(std::io::Cursor::new(&raw));
        dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = dec.read_info().ok()?;
        let mut buf = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).ok()?;
        buf.truncate(info.buffer_size());
        let bpp = match info.color_type {
            png::ColorType::Rgba => 4,
            png::ColorType::Rgb => 3,
            _ => return None,
        };
        return Some(DecodedRgb {
            width: info.width,
            height: info.height,
            bpp,
            data: buf,
        });
    }
    if raw.len() >= 2 && raw[0] == 0xFF && raw[1] == 0xD8 {
        let mut dec = zune_jpeg::JpegDecoder::new(&raw);
        let pixels = dec.decode().ok()?;
        let info = dec.info()?;
        let bpp = pixels.len() / (usize::from(info.width) * usize::from(info.height)).max(1);
        if bpp >= 3 {
            return Some(DecodedRgb {
                width: u32::from(info.width),
                height: u32::from(info.height),
                bpp,
                data: pixels,
            });
        }
    }
    None
}

/// Aspect-preserving `Cover` center-crop + smooth Bilinear interpolation into BGRA8888.
fn blit_cover_bilinear(src: &DecodedRgb, dst_bgra: &mut [u8], dst_w: u32, dst_h: u32) {
    if src.width == 0 || src.height == 0 || dst_w == 0 || dst_h == 0 || src.bpp < 3 {
        return;
    }
    let sw = src.width as f64;
    let sh = src.height as f64;
    let dw = dst_w as f64;
    let dh = dst_h as f64;

    // Cover scaling: fill entire destination without distortion, center-cropping excess axis
    let scale = (dw / sw).max(dh / sh);
    let visible_sw = dw / scale;
    let visible_sh = dh / scale;
    let offset_x = ((sw - visible_sw) * 0.5).max(0.0);
    let offset_y = ((sh - visible_sh) * 0.5).max(0.0);

    let max_sx = (src.width - 1) as usize;
    let max_sy = (src.height - 1) as usize;
    let stride = src.width as usize * src.bpp;
    let bpp = src.bpp;
    let data = &src.data;

    for y in 0..dst_h {
        let fy = offset_y + ((f64::from(y) + 0.5) * visible_sh / dh) - 0.5;
        let fy = fy.clamp(0.0, max_sy as f64);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(max_sy);
        let wy = ((fy - y0 as f64) * 256.0) as u32;
        let iwy = 256 - wy;
        let row0 = y0 * stride;
        let row1 = y1 * stride;

        for x in 0..dst_w {
            let fx = offset_x + ((f64::from(x) + 0.5) * visible_sw / dw) - 0.5;
            let fx = fx.clamp(0.0, max_sx as f64);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(max_sx);
            let wx = ((fx - x0 as f64) * 256.0) as u32;
            let iwx = 256 - wx;

            let i00 = row0 + x0 * bpp;
            let i10 = row0 + x1 * bpp;
            let i01 = row1 + x0 * bpp;
            let i11 = row1 + x1 * bpp;
            let doff = ((y * dst_w + x) * 4) as usize;
            if i11 + 2 < data.len() && doff + 3 < dst_bgra.len() {
                let w00 = iwx * iwy;
                let w10 = wx * iwy;
                let w01 = iwx * wy;
                let w11 = wx * wy;
                let r = (u32::from(data[i00]) * w00
                    + u32::from(data[i10]) * w10
                    + u32::from(data[i01]) * w01
                    + u32::from(data[i11]) * w11
                    + 32768)
                    >> 16;
                let g = (u32::from(data[i00 + 1]) * w00
                    + u32::from(data[i10 + 1]) * w10
                    + u32::from(data[i01 + 1]) * w01
                    + u32::from(data[i11 + 1]) * w11
                    + 32768)
                    >> 16;
                let b = (u32::from(data[i00 + 2]) * w00
                    + u32::from(data[i10 + 2]) * w10
                    + u32::from(data[i01 + 2]) * w01
                    + u32::from(data[i11 + 2]) * w11
                    + 32768)
                    >> 16;
                dst_bgra[doff] = b as u8;
                dst_bgra[doff + 1] = g as u8;
                dst_bgra[doff + 2] = r as u8;
                dst_bgra[doff + 3] = 255;
            }
        }
    }
}

impl WaylandSurfaceApp for KoraWallWaylandApp {
    fn on_event(&mut self, ev: SurfaceEvent, cmds: &mut Vec<SurfaceCommand>) {
        if matches!(
            ev,
            SurfaceEvent::Configured { .. } | SurfaceEvent::OutputAdded { .. }
        ) {
            self.drawn = false;
            cmds.push(SurfaceCommand::Redraw);
        } else if matches!(ev, SurfaceEvent::CloseRequested) {
            cmds.push(SurfaceCommand::Exit);
        }
    }

    fn tick_interval(&self) -> Option<Duration> {
        None // 0 Hz idle after committing wallpaper!
    }

    fn render(&mut self, slot: &mut ShmBufferSlot, width: u32, height: u32, _scale_120: u32) -> bool {
        if self.drawn {
            return false;
        }
        slot.ensure_size(width, height);
        let mut canvas = slot.canvas(&self.corners);
        canvas.clear_rect(Rect::new(0, 0, width as i32, height as i32), [28, 21, 17, 255]);

        if let Some(decoded) = decode_wallpaper_image(&self.wallpaper_path) {
            blit_cover_bilinear(&decoded, canvas.pixels, width, height);
        }
        slot.mark_damage(Rect::new(0, 0, width as i32, height as i32));
        // Immediately return transient PNG/JPEG decode heap to kernel!
        kora_sys::trim_allocator();
        self.drawn = true;
        true
    }
}
