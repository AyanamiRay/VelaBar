//! KoraOSD (`kora-osd` / `kosd`) — Click-through Wayland HUD overlay for Volume,
//! Brightness, Power Profile, CapsLock, plus Pure KWin `Meta+P` Display Switcher and
//! `Meta+Shift+Q` Session Power Menu (embeddable inside `kora-daemon`).

#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use kora_ipc::OsdKind;
use kora_wl::ShmBufferSlot;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    Mirror,
    Extend,
    ExternalOnly,
    InternalOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionAction {
    Lock,
    Logout,
    Suspend,
    Reboot,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsdState {
    pub kind: OsdKind,
    pub label: String,
    pub value: u8,
    pub muted: bool,
    pub expires_at: Instant,
}

/// Embeddable click-through OSD controller that frees `ShmBufferSlot` (`0 SHM`) when hidden.
pub struct OsdController {
    active: Option<OsdState>,
    pub shm: ShmBufferSlot,
}

impl Default for OsdController {
    fn default() -> Self {
        Self::new()
    }
}

impl OsdController {
    #[must_use]
    pub fn new() -> Self {
        Self {
            active: None,
            shm: ShmBufferSlot::new(),
        }
    }

    pub fn show(
        &mut self,
        kind: OsdKind,
        label: impl Into<String>,
        value: u8,
        muted: bool,
        now: Instant,
    ) {
        self.active = Some(OsdState {
            kind,
            label: label.into(),
            value: value.min(100),
            muted,
            expires_at: now + Duration::from_millis(1600),
        });
        self.shm.ensure_size(240, 56);
    }

    /// Tick expiry and release SHM backing buffer to `0` bytes once hidden.
    pub fn tick(&mut self, now: Instant) {
        if let Some(st) = &self.active {
            if now >= st.expires_at {
                self.active = None;
                self.shm.release_on_hide();
            }
        }
    }

    #[must_use]
    pub fn current(&self) -> Option<&OsdState> {
        self.active.as_ref()
    }

    /// Build the exact `kscreen-doctor` / `loginctl` command for Pure KWin Display Switcher (`Meta+P`).
    #[must_use]
    pub fn display_switch_command(mode: DisplayMode) -> (&'static str, &'static [&'static str]) {
        match mode {
            DisplayMode::Mirror => ("kscreen-doctor", &["output.eDP-1.enable", "output.HDMI-A-1.enable"]),
            DisplayMode::Extend => ("kscreen-doctor", &["output.HDMI-A-1.position.1920,0"]),
            DisplayMode::ExternalOnly => ("kscreen-doctor", &["output.eDP-1.disable", "output.HDMI-A-1.enable"]),
            DisplayMode::InternalOnly => ("kscreen-doctor", &["output.eDP-1.enable", "output.HDMI-A-1.disable"]),
        }
    }

    /// Build the session power action command (`Meta+Shift+Q` Session Power Menu).
    #[must_use]
    pub fn session_action_command(action: SessionAction) -> (&'static str, &'static [&'static str]) {
        match action {
            SessionAction::Lock => ("kora-lock", &["lock"]),
            SessionAction::Logout => ("loginctl", &["terminate-user", ""]),
            SessionAction::Suspend => ("systemctl", &["suspend"]),
            SessionAction::Reboot => ("systemctl", &["reboot"]),
            SessionAction::Shutdown => ("systemctl", &["poweroff"]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osd_allocates_when_shown_and_releases_shm_after_timeout() {
        let t0 = Instant::now();
        let mut osd = OsdController::new();
        osd.show(OsdKind::Volume, "Volume", 75, false, t0);
        assert!(osd.current().is_some());
        assert!(osd.shm.byte_len() > 0);

        osd.tick(t0 + Duration::from_secs(2));
        assert!(osd.current().is_none());
        assert_eq!(osd.shm.byte_len(), 0);
    }
}
