//! KoraBar — Pure-Wayland desktop bar with `bar | floating | islands` geometry,
//! Display-Diff 0 Hz idle rendering, OKLCH wallpaper accent sync, hardware capsules,
//! Pomodoro ring, Caffeine toggle, sandboxed `widgets.toml`, and `KoraShell` IPC integration.

#![forbid(unsafe_code)]

pub mod cli;
pub mod config;
pub mod layout;
pub mod render;
pub mod services;
pub mod spawn;
pub mod telemetry;
pub mod wayland_app;
