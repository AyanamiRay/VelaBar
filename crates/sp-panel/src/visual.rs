//! Compositor-aware X11 visual & colormap discovery (32-bit ARGB with automatic 24-bit fallback).
//!
//! When an X11 compositor (`picom`, `metacity`, `compiz`, `xfwm4`, `kwin`) owns
//! `_NET_WM_CM_S{screen}` AND the screen offers a 32-bit TrueColor visual, windows
//! use true ARGB transparency (clean anti-aliased rounded popup corners + `panel.opacity`).
//! Without a compositor (e.g. plain Xorg or Xvfb), we automatically fall back to the
//! default 24-bit opaque visual — ZERO black-box transparency bugs!

use anyhow::Result;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Colormap, ColormapAlloc, ConnectionExt, VisualClass, Visualid, Window};

use crate::atoms::Atoms;

/// Resolved visual, depth, and colormap used to create dock, popup, and tooltip windows.
#[derive(Debug, Clone, Copy)]
pub struct WindowVisual {
    pub depth: u8,
    pub visual_id: Visualid,
    pub colormap: Colormap,
    pub owns_colormap: bool,
    pub composited: bool,
}

impl WindowVisual {
    /// Discover the best visual for `screen_num`, checking compositor presence first.
    pub fn discover<C: Connection>(
        conn: &C,
        screen_num: usize,
        root: Window,
        atoms: &Atoms,
    ) -> Result<Self> {
        let screen = &conn.setup().roots[screen_num];
        let compositor_running = conn
            .get_selection_owner(atoms.net_wm_cm_s)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.owner != 0);

        if compositor_running {
            if let Some(argb_visual) = find_argb32_visual(screen) {
                let cmap = conn.generate_id()?;
                if conn
                    .create_colormap(ColormapAlloc::NONE, cmap, root, argb_visual)
                    .is_ok()
                {
                    tracing::info!(
                        visual = argb_visual,
                        "compositor active — enabled 32-bit ARGB transparency"
                    );
                    return Ok(Self {
                        depth: 32,
                        visual_id: argb_visual,
                        colormap: cmap,
                        owns_colormap: true,
                        composited: true,
                    });
                }
            }
        }

        Ok(Self {
            depth: screen.root_depth,
            visual_id: screen.root_visual,
            colormap: screen.default_colormap,
            owns_colormap: false,
            composited: false,
        })
    }

    /// Pack an RGBA color into a background pixel matching this visual's depth
    /// (prevents first-frame black/white flash when mapping new windows!).
    #[must_use]
    pub fn background_pixel(&self, rgba: [u8; 4]) -> u32 {
        if self.composited && self.depth == 32 {
            // Transparent 0 allows compositor to blend true rounded corners cleanly
            0
        } else {
            (u32::from(rgba[0]) << 16) | (u32::from(rgba[1]) << 8) | u32::from(rgba[2])
        }
    }

    pub fn free<C: Connection>(&self, conn: &C) {
        if self.owns_colormap {
            let _ = conn.free_colormap(self.colormap);
        }
    }
}

fn find_argb32_visual(screen: &x11rb::protocol::xproto::Screen) -> Option<Visualid> {
    for depth in &screen.allowed_depths {
        if depth.depth != 32 {
            continue;
        }
        for vis in &depth.visuals {
            if vis.class == VisualClass::TRUE_COLOR {
                return Some(vis.visual_id);
            }
        }
    }
    None
}
