//! Pure-Rust, `#![forbid(unsafe_code)]` MIT-SHM 1.2 (`AttachFd` + `memfd_create`)
//! zero-socket-copy X11 blitter with dirty sub-rectangle support and automatic
//! chunked `put_image` fallback.
//!
//! Why this is fast AND 100% safe Rust:
//! - On Linux Xorg/Xvfb with MIT-SHM >= 1.2, we allocate an anonymous `memfd` via
//!   safe `rustix::fs::memfd_create`, attach it to X11 via `shm::attach_fd`, write
//!   only the dirty sub-rect via safe `FileExt::write_all_at`, and issue a single
//!   28-byte `shm::put_image` request — zero pixel bytes cross the X11 Unix socket!
//! - On remote X11 (SSH forwarding) or servers without MIT-SHM 1.2, we seamlessly
//!   fall back to chunked `xproto::put_image` restricted to ONLY the dirty sub-rect.

use anyhow::Result;
use tiny_skia::Pixmap;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, Gcontext, ImageFormat, Window};

use crate::layout::Rect;
use crate::visual::WindowVisual;

#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(target_os = "linux")]
use std::os::unix::fs::FileExt;
#[cfg(target_os = "linux")]
use x11rb::protocol::shm::{self, ConnectionExt as ShmExt};
#[cfg(target_os = "linux")]
use x11rb::wrapper::ConnectionExt as WrapperExt;

/// Stateful X11 blitter that reuses its conversion buffer and optional MIT-SHM segment.
pub struct ShmBlitter {
    buf: Vec<u8>,
    #[cfg(target_os = "linux")]
    shm_supported: Option<bool>,
    #[cfg(target_os = "linux")]
    shm_seg: Option<ShmBuffer>,
}

#[cfg(target_os = "linux")]
struct ShmBuffer {
    seg: shm::Seg,
    file: File,
    capacity: usize,
}

impl Default for ShmBlitter {
    fn default() -> Self {
        Self::new()
    }
}

impl ShmBlitter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            #[cfg(target_os = "linux")]
            shm_supported: None,
            #[cfg(target_os = "linux")]
            shm_seg: None,
        }
    }

    /// Release excess staging memory (e.g. after a large popup closes).
    pub fn shrink_to_bar(&mut self, max_bytes: usize) {
        if self.buf.capacity() > max_bytes.saturating_mul(2).max(262_144) {
            self.buf.clear();
            self.buf.shrink_to(max_bytes.max(65_536));
        }
    }

    /// Detach any active MIT-SHM segment cleanly before shutting down the X11 connection.
    pub fn detach<C: Connection>(&mut self, conn: &C) {
        #[cfg(target_os = "linux")]
        if let Some(sb) = self.shm_seg.take() {
            let _ = conn.shm_detach(sb.seg);
            let _ = conn.flush();
        }
        #[cfg(not(target_os = "linux"))]
        let _ = conn;
    }

    /// Blit either the whole `pixmap` (`dirty = None`) or only a dirty sub-rectangle
    /// (`dirty = Some(rect)`) to an X11 window.
    pub fn blit<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        gc: Gcontext,
        visual: &WindowVisual,
        pixmap: &Pixmap,
        dirty: Option<Rect>,
    ) -> Result<()> {
        let pw = pixmap.width() as i32;
        let ph = pixmap.height() as i32;
        if pw <= 0 || ph <= 0 {
            return Ok(());
        }

        let region = match dirty {
            Some(r) => {
                let x0 = r.x.clamp(0, pw);
                let y0 = r.y.clamp(0, ph);
                let x1 = r.right().clamp(0, pw);
                let y1 = (r.y + r.h).clamp(0, ph);
                if x1 <= x0 || y1 <= y0 {
                    return Ok(());
                }
                Rect::new(x0, y0, x1 - x0, y1 - y0)
            }
            None => Rect::new(0, 0, pw, ph),
        };

        #[cfg(target_os = "linux")]
        if self.try_blit_shm(conn, win, gc, visual, pixmap, region) {
            return Ok(());
        }

        blit_fallback_subrect(conn, win, gc, visual, pixmap, region, &mut self.buf)
    }

    #[cfg(target_os = "linux")]
    fn try_blit_shm<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        gc: Gcontext,
        visual: &WindowVisual,
        pixmap: &Pixmap,
        region: Rect,
    ) -> bool {
        let supported = *self.shm_supported.get_or_insert_with(|| {
            conn.shm_query_version()
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|v| (v.major_version, v.minor_version) >= (1, 2))
        });
        if !supported {
            return false;
        }

        let rw = region.w as usize;
        let rh = region.h as usize;
        let needed = rw * rh * 4;
        if needed == 0 {
            return true;
        }

        // Ensure SHM memfd segment is allocated and large enough
        let need_alloc = self.shm_seg.as_ref().is_none_or(|s| s.capacity < needed);
        if need_alloc {
            if let Some(old) = self.shm_seg.take() {
                let _ = conn.shm_detach(old.seg);
            }
            let alloc_cap = needed.next_power_of_two().max(262_144);
            match create_shm_buffer(conn, alloc_cap) {
                Some(sb) => self.shm_seg = Some(sb),
                None => {
                    self.shm_supported = Some(false);
                    return false;
                }
            }
        }

        // Convert only the dirty rectangle from premultiplied RGBA to X11 BGRA
        if self.buf.len() < needed {
            self.buf.resize(needed, 0);
        }
        pack_subrect_bgra(
            pixmap,
            region,
            visual.composited && visual.depth == 32,
            &mut self.buf[..needed],
        );

        let Some(sb) = self.shm_seg.as_ref() else {
            return false;
        };
        if sb.file.write_all_at(&self.buf[..needed], 0).is_err() {
            return false;
        }

        if conn
            .shm_put_image(
                win,
                gc,
                region.w as u16,
                region.h as u16,
                0,
                0,
                region.w as u16,
                region.h as u16,
                region.x as i16,
                region.y as i16,
                visual.depth,
                ImageFormat::Z_PIXMAP.into(),
                false,
                sb.seg,
                0,
            )
            .is_err()
        {
            self.shm_supported = Some(false);
            return false;
        }

        // Sync ensures Xorg has read the shared segment before the next frame overwrites it.
        // Takes ~30 microseconds over local Unix socket and avoids double-buffering RAM.
        let _ = conn.sync();
        true
    }
}

#[cfg(target_os = "linux")]
fn create_shm_buffer<C: Connection>(conn: &C, capacity: usize) -> Option<ShmBuffer> {
    use rustix::fs::MemfdFlags;

    let fd = rustix::fs::memfd_create(c"smooth-panel-shm", MemfdFlags::CLOEXEC).ok()?;
    let file = File::from(fd);
    file.set_len(capacity as u64).ok()?;
    let dup = file.try_clone().ok()?;
    let seg = conn.generate_id().ok()?;
    // read_only = true: Xorg only reads pixel data from our memfd
    conn.shm_attach_fd(seg, dup, true).ok()?;
    conn.sync().ok()?;
    Some(ShmBuffer {
        seg,
        file,
        capacity,
    })
}

fn pack_subrect_bgra(pixmap: &Pixmap, region: Rect, preserve_alpha: bool, out: &mut [u8]) {
    let pw = pixmap.width() as usize;
    let src = pixmap.data();
    let rw = region.w as usize;
    let rh = region.h as usize;
    let rx = region.x as usize;
    let ry = region.y as usize;

    for row in 0..rh {
        let src_row_off = ((ry + row) * pw + rx) * 4;
        let dst_row_off = row * rw * 4;
        for col in 0..rw {
            let si = src_row_off + col * 4;
            let di = dst_row_off + col * 4;
            out[di] = src[si + 2];
            out[di + 1] = src[si + 1];
            out[di + 2] = src[si];
            out[di + 3] = if preserve_alpha { src[si + 3] } else { 255 };
        }
    }
}

/// Fallback X11 `put_image` that still transmits ONLY the dirty sub-rectangle in safe chunks.
fn blit_fallback_subrect<C: Connection>(
    conn: &C,
    win: Window,
    gc: Gcontext,
    visual: &WindowVisual,
    pixmap: &Pixmap,
    region: Rect,
    buf: &mut Vec<u8>,
) -> Result<()> {
    let rw = region.w as usize;
    let rh = region.h as usize;
    if rw == 0 || rh == 0 {
        return Ok(());
    }
    let row_bytes = rw * 4;
    let max_chunk_bytes = 200_000usize;
    let strip_rows = (max_chunk_bytes / row_bytes).max(1);
    let needed = strip_rows.min(rh) * row_bytes;
    if buf.len() < needed {
        buf.resize(needed, 0);
    }

    let preserve_alpha = visual.composited && visual.depth == 32;
    let mut y = 0usize;
    while y < rh {
        let rows = (rh - y).min(strip_rows);
        let sub = Rect::new(region.x, region.y + y as i32, region.w, rows as i32);
        let slice_len = rows * row_bytes;
        pack_subrect_bgra(pixmap, sub, preserve_alpha, &mut buf[..slice_len]);
        conn.put_image(
            ImageFormat::Z_PIXMAP,
            win,
            gc,
            region.w as u16,
            rows as u16,
            region.x as i16,
            (region.y + y as i32) as i16,
            0,
            visual.depth,
            &buf[..slice_len],
        )?;
        y += rows;
    }
    conn.flush()?;
    Ok(())
}
