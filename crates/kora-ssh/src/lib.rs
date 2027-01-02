//! Zero-handshake SSH host catalog, `~/.ssh/config` importer, lazy single-thread Tokio
//! transport manager, SFTP Quick-Edit tmpfs security layer, dynamic port forwarding &
//! Auto Port-Forward Hint detector, managed `ControlMaster` fallback, and passive-only
//! remote Shell Integration for `KoraShell`.

#![forbid(unsafe_code)]

pub mod hosts;
pub mod integration;
pub mod runtime;
pub mod sftp;
pub mod tunnel;

pub use hosts::{HostCatalog, HostEntry, PortForwardSpec};
pub use integration::{remote_shell_integration_snippet, ShellKind};
pub use runtime::{ActiveSshSession, LazySshRuntime};
pub use sftp::{validate_safe_upload_path, QuickEditSession, SftpTransferWindow};
pub use tunnel::{check_local_port_available, detect_listening_port_hint, PortHint};
