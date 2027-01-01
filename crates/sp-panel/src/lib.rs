//! Pure-Rust X11 EWMH dock panel, vector renderer, interactive popups,
//! smooth hover tooltips, XEmbed + D-Bus SNI tray, and multi-monitor runtime.

pub mod atoms;
pub mod ewmh;
pub mod icon_cache;
pub mod layout;
pub mod popup;
pub mod render;
pub mod runtime;
pub mod shm_blit;
pub mod sni;
pub mod theme;
pub mod tooltip;
pub mod tray;
pub mod visual;
pub mod x11_env;
