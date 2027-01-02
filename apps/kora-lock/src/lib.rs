//! KoraLock (`kora-lock` / `klk`) — Pure-Wayland `ext_session_lock_v1` screen locker &
//! `ext_idle_notify_v1` idle controller.
//!
//! Zero-Compromise Reliability & Security invariants:
//! - **Suspend-Lock Race Prevention**: holds the `logind` `PrepareForSleep` delay inhibitor
//!   until the compositor explicitly delivers `ext_session_lock_v1::locked` (`sleep_inhibitor_held`
//!   ONLY releases AFTER `compositor_locked == true`!).
//! - **Dynamic Multi-Monitor Hotplug**: binds a fresh lock surface immediately whenever a new
//!   `wl_output` appears while locked so hotplugged displays can NEVER leak desktop frames.
//! - **Crash-Isolated Auth**: delegates password checks to `klk-sys` (`/sbin/unix_chkpwd`),
//!   with zero `libpam` linked into the locker process.
//! - **Emergency `logind` `Session::Unlock` Listener**: recovers cleanly if an admin runs
//!   `loginctl unlock-session`.
//! - **Ecosystem Vault Integration**: broadcasts `BusMessage::VaultLockAll` and
//!   `BusMessage::SensitiveModalActive` immediately on lock.

#![forbid(unsafe_code)]

pub mod cli;
pub mod logind;

use std::collections::BTreeSet;

use kora_input::TextInput;
use kora_ipc::{BusMessage, KoraBusClient};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockPhase {
    Unlocked,
    /// `ext_session_lock_manager_v1.lock()` requested; waiting for compositor `locked` ack.
    LockingPendingCompositorAck,
    /// Compositor confirmed `ext_session_lock_v1::locked` — safe to release sleep inhibitor!
    Locked,
}

/// Deterministic session-lock state machine verifying suspend-lock race prevention,
/// dynamic `wl_output` lock surfaces, `Session::Unlock` recovery, and `klk-sys` auth.
pub struct SessionLockMachine {
    phase: LockPhase,
    sleep_inhibitor_held: bool,
    locked_outputs: BTreeSet<String>,
    pub password_input: TextInput,
    pub failed_attempts: u32,
}

impl Default for SessionLockMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionLockMachine {
    #[must_use]
    pub fn new() -> Self {
        Self {
            phase: LockPhase::Unlocked,
            sleep_inhibitor_held: true,
            locked_outputs: BTreeSet::new(),
            password_input: TextInput::password(),
            failed_attempts: 0,
        }
    }

    #[must_use]
    pub const fn phase(&self) -> LockPhase {
        self.phase
    }

    #[must_use]
    pub const fn is_sleep_inhibitor_held(&self) -> bool {
        self.sleep_inhibitor_held
    }

    #[must_use]
    pub fn locked_output_count(&self) -> usize {
        self.locked_outputs.len()
    }

    /// Triggered by `logind` `PrepareForSleep(true)` or manual `kora-lock lock`.
    /// Acquires/keeps the sleep inhibitor held and broadcasts `VaultLockAll` + `SensitiveModalActive`.
    pub fn begin_lock(&mut self, outputs: &[String], bus: Option<&KoraBusClient>) {
        self.sleep_inhibitor_held = true;
        self.phase = LockPhase::LockingPendingCompositorAck;
        self.locked_outputs.clear();
        for o in outputs {
            self.locked_outputs.insert(o.clone());
        }
        self.password_input.scrub();
        if let Some(c) = bus {
            let _ = c.send(BusMessage::VaultLockAll {
                reason: "session_locked".into(),
            });
            let _ = c.send(BusMessage::SensitiveModalActive {
                active: true,
                source: "kora-lock".into(),
            });
        }
    }

    /// Called ONLY when the compositor delivers `ext_session_lock_v1::locked`.
    /// Releases the `logind` `PrepareForSleep` delay inhibitor strictly AFTER lock confirmation!
    pub fn on_compositor_locked_event(&mut self) {
        if self.phase == LockPhase::LockingPendingCompositorAck {
            self.phase = LockPhase::Locked;
            self.sleep_inhibitor_held = false;
        }
    }

    /// Called when a new `wl_output` is hotplugged during an active lock session.
    pub fn on_output_hotplugged(&mut self, output_name: impl Into<String>) {
        if self.phase != LockPhase::Unlocked {
            self.locked_outputs.insert(output_name.into());
        }
    }

    /// Attempt unlock via `klk-sys` isolated `/sbin/unix_chkpwd` verifier.
    pub fn try_unlock_with_password(
        &mut self,
        username: &str,
        bus: Option<&KoraBusClient>,
    ) -> bool {
        let mut pwd = self.password_input.text().to_string();
        self.password_input.scrub();
        let ok = matches!(
            klk_sys::verify_user_password(username, &mut pwd),
            klk_sys::AuthOutcome::Authenticated
        );
        if ok {
            self.complete_unlock(bus);
            true
        } else {
            self.failed_attempts += 1;
            false
        }
    }

    /// Triggered by `logind` `Session::Unlock` signal (`loginctl unlock-session`).
    pub fn on_logind_external_unlock(&mut self, bus: Option<&KoraBusClient>) {
        self.complete_unlock(bus);
    }

    fn complete_unlock(&mut self, bus: Option<&KoraBusClient>) {
        self.password_input.scrub();
        self.phase = LockPhase::Unlocked;
        self.locked_outputs.clear();
        self.failed_attempts = 0;
        // Re-arm sleep delay inhibitor for the next suspend cycle
        self.sleep_inhibitor_held = true;
        if let Some(c) = bus {
            let _ = c.send(BusMessage::SensitiveModalActive {
                active: false,
                source: "kora-lock".into(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspend_inhibitor_is_never_released_before_compositor_locked_ack() {
        let mut lock = SessionLockMachine::new();
        assert!(lock.is_sleep_inhibitor_held());

        // Step 1: PrepareForSleep(true) triggers begin_lock -> inhibitor MUST stay held!
        lock.begin_lock(&["eDP-1".into()], None);
        assert_eq!(lock.phase(), LockPhase::LockingPendingCompositorAck);
        assert!(
            lock.is_sleep_inhibitor_held(),
            "sleep inhibitor released prematurely before compositor locked ack!"
        );

        // Step 2: Hotplug external monitor while locking -> gets lock surface automatically
        lock.on_output_hotplugged("HDMI-A-1");
        assert_eq!(lock.locked_output_count(), 2);

        // Step 3: Compositor delivers `ext_session_lock_v1::locked` -> NOW release inhibitor
        lock.on_compositor_locked_event();
        assert_eq!(lock.phase(), LockPhase::Locked);
        assert!(!lock.is_sleep_inhibitor_held());

        // Step 4: `loginctl unlock-session` unlocks and re-arms inhibitor
        lock.on_logind_external_unlock(None);
        assert_eq!(lock.phase(), LockPhase::Unlocked);
        assert!(lock.is_sleep_inhibitor_held());
    }
}
