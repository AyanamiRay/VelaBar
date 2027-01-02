//! Live `Background` `zwlr_layer_shell_v1` wallpaper presenter for `KoraWall` (`0 Hz` after commit).

use std::path::PathBuf;
use std::time::Duration;

use kora_draw::canvas::CornerMaskTable;
use kora_draw::Rect;
use kora_wl::{
    LayerAnchor, LayerKind, ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole,
    WaylandSurfaceApp,
};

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
        SurfaceRole::Layer {
            namespace: "kora-wall".into(),
            layer: LayerKind::Background,
            anchor: LayerAnchor::FULLSCREEN,
            width: 0,
            height: 0,
            exclusive_zone: -1,
            exclusive_keyboard: false,
            click_through: true,
            request_blur: false,
        }
    }
}

impl WaylandSurfaceApp for KoraWallWaylandApp {
    fn on_event(&mut self, ev: SurfaceEvent, cmds: &mut Vec<SurfaceCommand>) {
        if matches!(ev, SurfaceEvent::Configured { .. }) {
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

        if let Ok(file) = std::fs::File::open(&self.wallpaper_path) {
            let mut dec = png::Decoder::new(file);
            dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
            if let Ok(mut reader) = dec.read_info() {
                let mut buf = vec![0u8; reader.output_buffer_size()];
                if let Ok(info) = reader.next_frame(&mut buf) {
                    let bytes = &buf[..info.buffer_size()];
                    let bpp = match info.color_type {
                        png::ColorType::Rgba => 4usize,
                        png::ColorType::Rgb => 3usize,
                        _ => 0,
                    };
                    if bpp >= 3 && info.width > 0 && info.height > 0 {
                        for y in 0..height {
                            let sy = ((u64::from(y) * u64::from(info.height)) / u64::from(height)) as usize;
                            for x in 0..width {
                                let sx = ((u64::from(x) * u64::from(info.width)) / u64::from(width)) as usize;
                                let soff = (sy * info.width as usize + sx) * bpp;
                                let doff = ((y * width + x) * 4) as usize;
                                if soff + 2 < bytes.len() && doff + 3 < canvas.pixels.len() {
                                    canvas.pixels[doff] = bytes[soff + 2];
                                    canvas.pixels[doff + 1] = bytes[soff + 1];
                                    canvas.pixels[doff + 2] = bytes[soff];
                                    canvas.pixels[doff + 3] = 255;
                                }
                            }
                        }
                    }
                }
            }
        }
        // Immediately return transient PNG decode heap to kernel!
        kora_sys::trim_allocator();
        self.drawn = true;
        true
    }
}
