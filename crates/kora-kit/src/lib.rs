//! Unified private shared foundation library (`libkora_kit.so`, installed to
//! `/usr/lib/kora/libkora_kit.so`) re-exporting all Kora core crates so every Kora
//! component shares common read-only `.text` pages while preserving independent
//! `/proc/<pid>/exe` identities, `.desktop` authorizations, and `systemd` sandboxes.

#![forbid(unsafe_code)]

pub use kora_draw as draw;
pub use kora_input as input;
pub use kora_ipc as ipc;
pub use kora_redact as redact;
pub use kora_sys as sys;
pub use kora_theme as theme;
pub use kora_vault as vault;
pub use kora_wl as wl;

/// ABI version stamped into `libkora_kit.so` for diagnostic verification by `kora doctor`.
pub const KORA_KIT_ABI_VERSION: u32 = 1;
