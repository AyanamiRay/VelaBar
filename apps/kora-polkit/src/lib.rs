//! KoraPolkit (`kora-polkit` / `kpolkit`) — Pure-Wayland `org.freedesktop.PolicyKit1.AuthenticationAgent`
//! bridging Debian/Ubuntu's `setuid` `/usr/lib/polkit-1/polkit-agent-helper-1`.
//!
//! Security highlights:
//! - `kora-polkit.service` is intentionally exempted from `NoNewPrivileges=yes` so the
//!   `setuid` `polkit-agent-helper-1` subprocess executes cleanly.
//! - Uses `kora_input::TextInput::password()` + `mlock`/`MADV_DONTDUMP`/`Zeroize`.
//! - Broadcasts `BusMessage::SensitiveModalActive` while the dialog is visible so `KoraShot`
//!   and `KoraClip` refuse capture.

#![forbid(unsafe_code)]

pub mod cli;
pub mod agent;

use std::path::{Path, PathBuf};

use kora_input::TextInput;
use kora_ipc::{BusMessage, KoraBusClient};
use kora_wl::ShmBufferSlot;

pub const HELPER_CANDIDATES: &[&str] = &[
    "/usr/lib/polkit-1/polkit-agent-helper-1",
    "/usr/libexec/polkit-agent-helper-1",
    "/usr/lib/x86_64-linux-gnu/polkit-1/polkit-agent-helper-1",
];

#[must_use]
pub fn locate_polkit_helper() -> Option<PathBuf> {
    HELPER_CANDIDATES
        .iter()
        .map(Path::new)
        .find(|p| p.is_file())
        .map(Path::to_path_buf)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolkitRequest {
    pub action_id: String,
    pub message: String,
    pub cookie: String,
    pub user: String,
}

/// Active Polkit authentication modal state machine with automatic `SensitiveModalActive`
/// IPC guard and `Zeroize` password scrubbing on close.
pub struct PolkitModal {
    pub active_request: Option<PolkitRequest>,
    pub password_input: TextInput,
    pub shm: ShmBufferSlot,
}

impl Default for PolkitModal {
    fn default() -> Self {
        Self::new()
    }
}

impl PolkitModal {
    #[must_use]
    pub fn new() -> Self {
        Self {
            active_request: None,
            password_input: TextInput::password(),
            shm: ShmBufferSlot::new(),
        }
    }

    pub fn begin_auth(&mut self, req: PolkitRequest, bus: Option<&KoraBusClient>) {
        self.password_input.scrub();
        self.active_request = Some(req);
        self.shm.ensure_size(420, 220);
        if let Some(c) = bus {
            let _ = c.send(BusMessage::SensitiveModalActive {
                active: true,
                source: "kora-polkit".into(),
            });
        }
    }

    pub fn finish_auth(&mut self, bus: Option<&KoraBusClient>) {
        self.password_input.scrub();
        self.active_request = None;
        self.shm.release_on_hide();
        if let Some(c) = bus {
            let _ = c.send(BusMessage::SensitiveModalActive {
                active: false,
                source: "kora-polkit".into(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polkit_modal_scrubs_password_and_releases_shm_on_finish() {
        let mut m = PolkitModal::new();
        m.begin_auth(
            PolkitRequest {
                action_id: "org.freedesktop.policykit.exec".into(),
                message: "Authentication required".into(),
                cookie: "cookie-1".into(),
                user: "alice".into(),
            },
            None,
        );
        m.password_input.commit_str("hunter2");
        assert_eq!(m.password_input.display_text(), "•••••••");
        assert!(m.shm.byte_len() > 0);

        m.finish_auth(None);
        assert!(m.password_input.is_empty());
        assert_eq!(m.shm.byte_len(), 0);
    }
}
