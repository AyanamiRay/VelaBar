//! KoraShell (`kora-shell` / `kshell`) — Pure-Wayland single-instance multi-window
//! terminal emulator & SSH/SFTP operations workbench.

#![forbid(unsafe_code)]

pub mod cli;
pub mod guards;
pub mod layout;
pub mod logging;
pub mod pty_session;
pub mod renderer;
pub mod ux;
pub mod wayland_app;
