//! KoraNotify (`kora-notify` / `kntf`) — Pure-Rust `org.freedesktop.Notifications` v1.2
//! daemon, live top-right `Top` layer Wayland toast renderer, & embeddable `kora-daemon` module.
//!
//! Features:
//! - Strict Freedesktop HTML subset sanitizer (`<b>`, `<i>`, `<u>`, `<a href>`) stripping
//!   all unsafe tags/scripts/images.
//! - Bounded 50-item RAM-only history (`NotificationCenter`), hover pause, urgency routing.
//! - Automatic Screencast Safe-Guard DND: suppresses non-critical popups during screen sharing.
//! - Releases backing `ShmBufferSlot` (`0 SHM`) when no popup is visible!

#![forbid(unsafe_code)]

pub mod cli;
pub mod dbus;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use kora_draw::canvas::{CornerMaskTable, UiGlyph};
use kora_draw::font_cache::MappedFontSet;
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_draw::Rect;
use kora_theme::palette::{KoraTheme, ThemeMode};
use kora_theme::paths::KoraPaths;
use kora_wl::{
    LayerAnchor, LayerKind, ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole,
    WaylandSurfaceApp,
};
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
                || now.saturating_duration_since(*created)
                    < Duration::from_millis(u64::from(item.expire_timeout_ms))
        });
        if self.active.is_empty() && self.shm.is_mapped() {
            self.shm.release_on_hide();
        }
    }

    /// Compute exact duration until the next active notification expires (`None` => `0 Hz` sleep).
    #[must_use]
    pub fn next_expiry(&self, now: Instant) -> Option<Duration> {
        if self.hover_paused {
            return None;
        }
        self.active
            .iter()
            .filter(|(item, _)| item.urgency != Urgency::Critical)
            .map(|(item, created)| {
                let ttl = Duration::from_millis(u64::from(item.expire_timeout_ms));
                ttl.saturating_sub(now.saturating_duration_since(*created))
            })
            .min()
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
    pub fn active_items(&self) -> Vec<NotificationItem> {
        self.active.iter().map(|(i, _)| i.clone()).collect()
    }

    #[must_use]
    pub fn history(&self) -> &VecDeque<NotificationItem> {
        &self.history
    }
}

/// Live top-right `Top`-layer Wayland notification toast with hover-pause, click-to-dismiss,
/// HiDPI scaling, and guaranteed `0 SHM` release upon expiry.
pub struct NotifyWaylandToast {
    item: NotificationItem,
    remaining_ms: u64,
    last_tick: Instant,
    hovered: bool,
    atlas: GlyphAtlas,
    corners: CornerMaskTable,
    theme: KoraTheme,
}

impl NotifyWaylandToast {
    pub fn new(paths: &KoraPaths, item: NotificationItem, theme: KoraTheme) -> Self {
        let fonts = MappedFontSet::load_or_discover(&paths.font_cache_file(), "Inter");
        let ttl = if item.expire_timeout_ms == 0 {
            5000
        } else {
            item.expire_timeout_ms
        };
        Self {
            item,
            remaining_ms: u64::from(ttl),
            last_tick: Instant::now(),
            hovered: false,
            atlas: GlyphAtlas::new(fonts),
            corners: CornerMaskTable::new(),
            theme,
        }
    }

    #[must_use]
    pub fn default_theme() -> KoraTheme {
        KoraTheme::for_mode(ThemeMode::Dark)
    }

    #[must_use]
    pub fn surface_role() -> SurfaceRole {
        SurfaceRole::Layer {
            namespace: "kora-notify".into(),
            layer: LayerKind::Top,
            anchor: LayerAnchor::TOP_RIGHT,
            width: 360,
            height: 88,
            exclusive_zone: 0,
            exclusive_keyboard: false,
            click_through: false,
            request_blur: true,
        }
    }
}

impl WaylandSurfaceApp for NotifyWaylandToast {
    fn on_event(&mut self, ev: SurfaceEvent, cmds: &mut Vec<SurfaceCommand>) {
        match ev {
            SurfaceEvent::Configured { .. } => cmds.push(SurfaceCommand::Redraw),
            SurfaceEvent::PointerMove { x, y } => {
                self.hovered = x >= 0.0 && y >= 0.0;
            }
            SurfaceEvent::PointerButton { pressed: true, .. } | SurfaceEvent::CloseRequested => {
                cmds.push(SurfaceCommand::HideAndReleaseShm);
                cmds.push(SurfaceCommand::Exit);
            }
            _ => {}
        }
    }

    fn on_tick(&mut self, now: Instant, cmds: &mut Vec<SurfaceCommand>) {
        let dt = now.saturating_duration_since(self.last_tick).as_millis() as u64;
        self.last_tick = now;
        if !self.hovered && self.item.urgency != Urgency::Critical {
            self.remaining_ms = self.remaining_ms.saturating_sub(dt);
            if self.remaining_ms == 0 {
                cmds.push(SurfaceCommand::HideAndReleaseShm);
                cmds.push(SurfaceCommand::Exit);
            }
        }
    }

    fn tick_interval(&self) -> Option<Duration> {
        if self.item.urgency == Urgency::Critical {
            None
        } else {
            Some(Duration::from_millis(250))
        }
    }

    fn render(&mut self, slot: &mut ShmBufferSlot, width: u32, height: u32, scale_120: u32) -> bool {
        slot.ensure_size(width, height);
        let s = (scale_120.max(60) as f32) / 120.0;
        let sc = |v: i32| ((v as f32) * s).round() as i32;
        let (w, h) = (width as i32, height as i32);
        let mut canvas = slot.canvas(&self.corners);
        canvas.clear_rect(Rect::new(0, 0, w, h), [0, 0, 0, 0]);
        let border = match self.item.urgency {
            Urgency::Critical => self.theme.danger,
            Urgency::Normal => self.theme.accent_start,
            Urgency::Low => self.theme.border,
        };
        canvas.draw_elevated_pill(
            Rect::new(sc(6), sc(6), (w - sc(12)).max(40), (h - sc(12)).max(32)),
            sc(12),
            self.theme.popup_bg,
            Some(self.theme.specular_top),
            Some(border),
        );
        canvas.draw_ui_glyph(
            UiGlyph::Bell,
            Rect::new(sc(18), sc(18), sc(20), sc(20)),
            border,
        );
        let title = format!("{} · {}", self.item.app_name, self.item.summary);
        canvas.draw_text_faded(
            &mut self.atlas,
            &title,
            sc(46),
            sc(33),
            (w - sc(64)).max(32),
            13.5 * s,
            self.theme.text_primary,
        );
        if !self.item.body.is_empty() {
            canvas.draw_text_faded(
                &mut self.atlas,
                &self.item.body,
                sc(18),
                sc(60),
                (w - sc(36)).max(32),
                12.5 * s,
                self.theme.text_muted,
            );
        }
        slot.mark_damage(Rect::new(0, 0, w, h));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizer_strips_scripts_and_screencast_enforces_auto_dnd_and_zero_shm() {
        let clean =
            sanitize_notification_body("<b>Build</b> <script>alert(1)</script>done &amp; ok");
        assert_eq!(clean, "Build done & ok");

        let t0 = Instant::now();
        let mut nc = NotificationCenter::new();
        nc.screencast_active = true;
        let (_, shown_normal) = nc.notify("mail", "Private OTP", "123456", Urgency::Normal, 3000, t0);
        assert!(!shown_normal);
        assert_eq!(nc.shm.byte_len(), 0);
        assert_eq!(nc.next_expiry(t0), None);

        // Critical notification still breaks through, then releases SHM when dismissed
        let (cid, shown_crit) = nc.notify("sys", "Battery 5%", "Plug in", Urgency::Critical, 5000, t0);
        assert!(shown_crit);
        assert!(nc.shm.byte_len() > 0);
        nc.dismiss(cid);
        assert_eq!(nc.shm.byte_len(), 0);
    }
}
