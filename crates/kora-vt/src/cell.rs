//! Compact `16 B` terminal cell representation with page-local `u16` overflow side-table.

use bitflags::bitflags;

bitflags! {
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct CellFlags: u16 {
        const BOLD          = 1 << 0;
        const DIM           = 1 << 1;
        const ITALIC        = 1 << 2;
        const UNDERLINE     = 1 << 3;
        const INVERSE       = 1 << 4;
        const STRIKE        = 1 << 5;
        const WIDE_CHAR     = 1 << 6;
        const WIDE_CONT     = 1 << 7;
        const HAS_EXTRA     = 1 << 8;
        const WRAPPED       = 1 << 9;
    }
}

/// Strictly 16-byte terminal cell (4 × 4-byte aligned words).
///
/// Layout:
/// - `ch`: Unicode scalar value (`u32`)
/// - `fg`: packed `0xAARRGGBB` (0 = default foreground)
/// - `bg`: packed `0xAARRGGBB` (0 = default background)
/// - `flags`: [`CellFlags`] (`u16`)
/// - `extra_idx`: page-local index into `ExtraCellData` side-table (`0` = none)
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: u32,
    pub fg: u32,
    pub bg: u32,
    pub flags: u16,
    pub extra_idx: u16,
}

const _: () = assert!(std::mem::size_of::<Cell>() == 16);

impl Default for Cell {
    fn default() -> Self {
        Self::blank()
    }
}

impl Cell {
    pub const BLANK: Self = Self {
        ch: ' ' as u32,
        fg: 0,
        bg: 0,
        flags: 0,
        extra_idx: 0,
    };

    #[inline]
    #[must_use]
    pub const fn blank() -> Self {
        Self::BLANK
    }

    #[inline]
    #[must_use]
    pub fn as_char(self) -> char {
        char::from_u32(self.ch).unwrap_or(' ')
    }
}

/// Overflow metadata stored only for rare cells (OSC 8 hyperlinks or multi-codepoint clusters).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtraCellData {
    pub combining: String,
    pub hyperlink: Option<String>,
}
