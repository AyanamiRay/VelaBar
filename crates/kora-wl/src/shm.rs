//! Zero-leak `wl_shm` single-slot pixel buffer manager backed by `kora_sys::WritableShmMmap`
//! (`memfd` on Linux) with explicit `release_on_hide()` so hidden popup surfaces retain
//! **0 KiB of SHM backing memory and 0 memfds**!

use std::ffi::CString;
use std::fs::File;

use kora_draw::canvas::{Canvas, CornerMaskTable};
use kora_draw::Rect;

/// Reusable CPU pixel buffer slot backing a Wayland `wl_shm` surface.
///
/// On Linux, when `allocate_memfd()` is used for live Wayland commits, pixels live directly
/// inside an `O_CLOEXEC` anonymous `memfd` (`WritableShmMmap`) with zero extra copy; calling
/// `release_on_hide()` drops the `MmapMut` and closes the `memfd` immediately (`0 memfd`!).
pub struct ShmBufferSlot {
    width: u32,
    height: u32,
    alloc_id: u64,
    next_alloc_id: u64,
    #[cfg(target_os = "linux")]
    memfd_buf: Option<kora_sys::WritableShmMmap>,
    fallback_pixels: Vec<u8>,
    dirty_rects: Vec<Rect>,
    mapped: bool,
}

impl Default for ShmBufferSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl ShmBufferSlot {
    #[must_use]
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            alloc_id: 0,
            next_alloc_id: 1,
            #[cfg(target_os = "linux")]
            memfd_buf: None,
            fallback_pixels: Vec::new(),
            dirty_rects: Vec::new(),
            mapped: false,
        }
    }

    #[must_use]
    pub const fn alloc_id(&self) -> u64 {
        self.alloc_id
    }

    /// Ensure the slot is allocated for `(width, height)` (`ARGB8888`, 4 bytes/pixel).
    /// Prefers zero-copy `memfd` on Linux so `shm_file()` can be passed straight to `wl_shm`.
    pub fn ensure_size(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        let needed = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        if self.width == w && self.height == h && self.byte_len() == needed && self.mapped {
            return;
        }
        self.width = w;
        self.height = h;
        self.alloc_id = self.next_alloc_id;
        self.next_alloc_id = self.next_alloc_id.wrapping_add(1).max(1);
        #[cfg(target_os = "linux")]
        {
            let name = CString::new("kora-wl-shm").expect("valid cstr");
            if let Ok(mm) = kora_sys::WritableShmMmap::create(&name, needed) {
                self.memfd_buf = Some(mm);
                self.fallback_pixels = Vec::new();
            } else {
                self.memfd_buf = None;
                self.fallback_pixels.resize(needed, 0);
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.fallback_pixels.resize(needed, 0);
        }
        self.dirty_rects.clear();
        self.dirty_rects
            .push(Rect::new(0, 0, w as i32, h as i32));
        self.mapped = true;
    }

    /// Destroy backing `memfd` / SHM memory immediately when a popup hides (`0 SHM` invariant).
    pub fn release_on_hide(&mut self) {
        self.mapped = false;
        self.width = 0;
        self.height = 0;
        self.alloc_id = 0;
        #[cfg(target_os = "linux")]
        {
            self.memfd_buf = None;
        }
        self.fallback_pixels = Vec::new();
        self.dirty_rects.clear();
        kora_sys::trim_allocator();
    }

    #[must_use]
    pub const fn is_mapped(&self) -> bool {
        self.mapped
    }

    #[must_use]
    pub fn byte_len(&self) -> usize {
        #[cfg(target_os = "linux")]
        if let Some(m) = &self.memfd_buf {
            return m.len();
        }
        self.fallback_pixels.len()
    }

    #[must_use]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn shm_file(&self) -> Option<&File> {
        self.memfd_buf.as_ref().map(|m| m.as_file())
    }

    pub fn mark_damage(&mut self, rect: Rect) {
        self.dirty_rects.push(rect);
    }

    pub fn take_damage(&mut self) -> Vec<Rect> {
        std::mem::take(&mut self.dirty_rects)
    }

    #[must_use]
    pub fn pixels(&self) -> &[u8] {
        #[cfg(target_os = "linux")]
        if let Some(m) = &self.memfd_buf {
            return m.as_bytes();
        }
        &self.fallback_pixels
    }

    /// Borrow a premultiplied `ARGB8888` [`Canvas`] for drawing directly into the SHM pool.
    pub fn canvas<'a>(&'a mut self, corners: &'a CornerMaskTable) -> Canvas<'a> {
        let width = self.width as i32;
        let height = self.height as i32;
        #[cfg(target_os = "linux")]
        let pixels = if let Some(m) = &mut self.memfd_buf {
            m.as_bytes_mut()
        } else {
            &mut self.fallback_pixels
        };
        #[cfg(not(target_os = "linux"))]
        let pixels = &mut self.fallback_pixels;

        Canvas {
            pixels,
            width,
            height,
            corners,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_slot_reuses_buffer_and_releases_to_zero_bytes_on_hide() {
        let mut slot = ShmBufferSlot::new();
        assert_eq!(slot.byte_len(), 0);
        slot.ensure_size(400, 40);
        assert_eq!(slot.byte_len(), 400 * 40 * 4);
        assert!(slot.is_mapped());

        slot.release_on_hide();
        assert!(!slot.is_mapped());
        assert_eq!(slot.byte_len(), 0);
    }
}
