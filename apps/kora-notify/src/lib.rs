//! KoraNotify (`kora-notify` / `kntf`) — Pure-Rust `org.freedesktop.Notifications` v1.2
//! daemon & embeddable library module for `kora-daemon`.
//!
//! Features:
//! - Strict Freedesktop HTML subset sanitizer (`<b>`, `<i>`, `<u>`, `<a href>`) stripping
//!   all unsafe tags/scripts/images.
//! - Bounded 50-item RAM-only history (`NotificationCenter`), hover pause, urgency routing.
//! - Automatic Screencast Safe-Guard DND: suppresses non-critical popups during screen sharing.
//! - Releases backing `ShmBufferSlot` (`0 SHM`) when no popup is visible!

#![forbid(unsafe_code)]

pub mod dbus;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use kora_wl::ShmBufferSlot;
use serde::{Deserialize, Serialize};

pub const MAX_HISTORY: usize = 50;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Urgency {
    Low,
    #[default]
    Normal,
    Critical,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationItem {
    pub id: u32,
    pub app_name: String,
    pub summary: String,
    pub body: String,
    pub urgency: Urgency,
    pub actions: Vec<(String, String)>,
    pub expire_timeout_ms: u32,
}

/// Strictly sanitize Freedesktop Notification markup (`<b>`, `<i>`, `<u>`, `<a>`) into clean
/// display text, eliminating `<script>`, `<img>`, and arbitrary HTML injection.
#[must_use]
pub fn sanitize_notification_body(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    let mut skip_script_body = false;
    let mut tag_buf = String::new();

    for ch in raw.chars() {
        if ch == '<' {
            in_tag = true;
            tag_buf.clear();
        } else if ch == '>' && in_tag {
            in_tag = false;
            let lower = tag_buf.trim().to_ascii_lowercase();
            if lower.starts_with("script") || lower.starts_with("style") {
                skip_script_body = true;
            } else if lower.starts_with("/script") || lower.starts_with("/style") {
                skip_script_body = false;
            }
        } else if in_tag {
            if tag_buf.len() < 64 {
                tag_buf.push(ch);
            }
        } else if !skip_script_body {
            out.push(ch);
        }
    }

    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .trim()
        .to_string()
}

/// Embeddable `KoraNotify` state store used both standalone and inside 3-in-1 `kora-daemon`.
pub struct NotificationCenter {
    next_id: u32,
    active: Vec<(NotificationItem, Instant)>,
    history: VecDeque<NotificationItem>,
    pub dnd: bool,
    pub screencast_active: bool,
    pub hover_paused: bool,
    pub shm: ShmBufferSlot,
}

impl Default for NotificationCenter {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationCenter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_id: 1,
            active: Vec::new(),
            history: VecDeque::with_capacity(MAX_HISTORY),
            dnd: false,
            screencast_active: false,
            hover_paused: false,
            shm: ShmBufferSlot::new(),
        }
    }

    /// Push a notification (sanitizing HTML body). Returns `(id, shown_popup)`.
    pub fn notify(
        &mut self,
        app_name: impl Into<String>,
        summary: impl Into<String>,
        raw_body: &str,
        urgency: Urgency,
        expire_timeout_ms: u32,
        now: Instant,
    ) -> (u32, bool) {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let item = NotificationItem {
            id,
            app_name: app_name.into(),
            summary: sanitize_notification_body(&summary.into()),
            body: sanitize_notification_body(raw_body),
            urgency,
            actions: Vec::new(),
            expire_timeout_ms: if expire_timeout_ms == 0 {
                5000
            } else {
                expire_timeout_ms
            },
        };

        if self.history.len() >= MAX_HISTORY {
            self.history.pop_back();
        }
        self.history.push_front(item.clone());

        let suppressed = (self.dnd || self.screencast_active) && urgency != Urgency::Critical;
        if suppressed {
            return (id, false);
        }

        self.active.push((item, now));
        self.shm.ensure_size(360, (self.active.len() as u32) * 86);
        (id, true)
    }

    /// Expire timed-out popups (paused while pointer hovers) and destroy SHM when empty!
    pub fn tick_expire(&mut self, now: Instant) {
        if self.hover_paused {
            return;
        }
        self.active.retain(|(item, created)| {
            item.urgency == Urgency::Critical
                || now.duration_since(*created) < Duration::from_millis(u64::from(item.expire_timeout_ms))
        });
        if self.active.is_empty() && self.shm.is_mapped() {
            self.shm.release_on_hide();
        }
    }

    pub fn dismiss(&mut self, id: u32) {
        self.active.retain(|(item, _)| item.id != id);
        if self.active.is_empty() {
            self.shm.release_on_hide();
        }
    }

    #[must_use]
    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    #[must_use]
    pub fn history(&self) -> &VecDeque<NotificationItem> {
        &self.history
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizer_strips_scripts_and_screencast_enforces_auto_dnd_and_zero_shm() {
        let clean = sanitize_notification_body("<b>Build</b> <script>alert(1)</script>done &amp; ok");
        assert_eq!(clean, "Build done & ok");

        let t0 = Instant::now();
        let mut nc = NotificationCenter::new();
        nc.screencast_active = true;
        let (_, shown_normal) = nc.notify("mail", "Private OTP", "123456", Urgency::Normal, 3000, t0);
        assert!(!shown_normal);
        assert_eq!(nc.shm.byte_len(), 0);

        // Critical notification still breaks through, then releases SHM when dismissed
        let (cid, shown_crit) = nc.notify("sys", "Battery 5%", "Plug in", Urgency::Critical, 5000, t0);
        assert!(shown_crit);
        assert!(nc.shm.byte_len() > 0);
        nc.dismiss(cid);
        assert_eq!(nc.shm.byte_len(), 0);
    }
}
