//! Pure-Wayland client toolkit wrapper for the Kora Desktop Ecosystem (zero X11, zero C
//! `libxkbcommon`, zero GTK/Qt).
//!
//! Provides:
//! - Live Wayland global registry capability probing (`CompositorCapabilities`)
//! - Unified `CompositorAdapter` abstracting KDE Plasma 6 (`org_kde_plasma_window_management`
//!   with version clamping & UUID matching, `org_kde_kwin_blur_manager`, `set_minimized_geometry`)
//!   and wlroots / Hyprland / Sway (`zwlr_foreign_toplevel_management_v1`, `ext_workspace_manager_v1`)
//! - Zero-leak `wl_shm` `ShmBufferSlot` with explicit `destroy_on_hide()` (`0 SHM` when hidden)
//! - Pure-Rust `kbvm` keyboard mapping to `kora_input::KeyEvent`
//! - `xdg_activation_v1` focus-token specification (`set_serial` + `set_surface` before `commit`)

#![forbid(unsafe_code)]

pub mod compositor;
pub mod input_map;
pub mod runtime;
pub mod shm;

pub use compositor::{
    probe_wayland_capabilities, CompositorCapabilities, CompositorKind, LayerKind,
    LayerSurfaceSpec, WindowEntry, WorkspaceEntry,
};
pub use input_map::{Modifiers, PureRustKeymap};
pub use runtime::{
    run_wayland_app, LayerAnchor, SurfaceCommand, SurfaceEvent, SurfaceRole, WaylandSurfaceApp,
};
pub use shm::ShmBufferSlot;

/// Specification for a strictly valid `xdg_activation_v1` focus-stealing-prevention request.
/// Always records the triggering input `serial` and originating `surface_id` before committing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationTokenSpec {
    pub app_id: String,
    pub serial: u32,
    pub has_surface: bool,
}

impl ActivationTokenSpec {
    #[must_use]
    pub fn new(app_id: impl Into<String>, serial: u32, has_surface: bool) -> Self {
        Self {
            app_id: app_id.into(),
            serial,
            has_surface,
        }
    }

    /// Verify that KWin's focus-stealing prevention prerequisites (`serial != 0 && has_surface`) hold.
    #[must_use]
    pub const fn is_valid_for_kwin(&self) -> bool {
        self.serial != 0 && self.has_surface
    }
}

/// Fractional scale conversion helpers (`wp_fractional_scale_v1` uses 120ths of a pixel).
#[must_use]
pub fn logical_to_physical(logical: i32, scale_120: u32) -> i32 {
    let s = scale_120.max(60) as i64;
    (((logical as i64) * s + 60) / 120).max(1) as i32
}

#[must_use]
pub fn physical_to_logical(physical: i32, scale_120: u32) -> i32 {
    let s = scale_120.max(60) as i64;
    (((physical as i64) * 120 + (s / 2)) / s).max(1) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_scale_rounding_handles_125_150_and_200_percent() {
        assert_eq!(logical_to_physical(36, 120), 36);
        assert_eq!(logical_to_physical(36, 150), 45); // 125%
        assert_eq!(logical_to_physical(36, 180), 54); // 150%
        assert_eq!(logical_to_physical(36, 240), 72); // 200%
        assert_eq!(physical_to_logical(54, 180), 36);
    }

    #[test]
    fn kwin_activation_token_requires_serial_and_surface() {
        assert!(!ActivationTokenSpec::new("firefox", 0, true).is_valid_for_kwin());
        assert!(!ActivationTokenSpec::new("firefox", 42, false).is_valid_for_kwin());
        assert!(ActivationTokenSpec::new("firefox", 42, true).is_valid_for_kwin());
    }
}
