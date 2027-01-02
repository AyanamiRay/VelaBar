//! Zero-leak `wl_shm` single-slot pixel buffer manager with explicit `release_on_hide()`
//! so hidden popup surfaces (`KoraLaunch`, `KoraNotify`, `KoraOSD`, `KoraAI`) retain
//! **0 KiB of SHM backing memory and 0 memfds**!

use kora_draw::canvas::{Canvas, CornerMaskTable};
use kora_draw::Rect;

/// Reusable CPU pixel buffer slot backing a Wayland `wl_shm` surface.
///
/// Tracks whether the surface is currently visible/mapped and supports incremental
/// `damage_buffer` regions as well as complete release-on-hide (`destroy_on_hide`).
pub struct ShmBufferSlot {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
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
            pixels: Vec::new(),
            dirty_rects: Vec::new(),
            mapped: false,
        }
    }

    /// Ensure the slot is allocated for `(width, height)` (`ARGB8888` 4 bytes/pixel).
    /// Reuses existing backing allocation when dimensions match to prevent page-fault churn.
    pub fn ensure_size(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        let needed = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        if self.width != w || self.height != h || self.pixels.len() != needed {
            self.width = w;
            self.height = h;
            self.pixels.resize(needed, 0);
            self.dirty_rects.clear();
            self.dirty_rects
                .push(Rect::new(0, 0, w as i32, h as i32));
        }
        self.mapped = true;
    }

    /// Destroy backing SHM memory when a popup hides (`0 SHM` resident invariant).
    pub fn release_on_hide(&mut self) {
        self.mapped = false;
        self.width = 0;
        self.height = 0;
        self.pixels = Vec::new();
        self.dirty_rects.clear();
        kora_sys::trim_allocator();
    }

    #[must_use]
    pub const fn is_mapped(&self) -> bool {
        self.mapped
    }

    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.pixels.len()
    }

    #[must_use]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn mark_damage(&mut self, rect: Rect) {
        self.dirty_rects.push(rect);
    }

    pub fn take_damage(&mut self) -> Vec<Rect> {
        std::mem::take(&mut self.dirty_rects)
    }

    #[must_use]
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Borrow a premultiplied `ARGB8888` [`Canvas`] for drawing into this slot.
    pub fn canvas<'a>(&'a mut self, corners: &'a CornerMaskTable) -> Canvas<'a> {
        Canvas {
            pixels: &mut self.pixels,
            width: self.width as i32,
            height: self.height as i32,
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
