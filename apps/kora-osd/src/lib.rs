//! KoraOSD (`kora-osd` / `kosd`) — Click-through Wayland HUD overlay for Volume,
//! Brightness, Power Profile, CapsLock, plus Pure KWin `Meta+P` Display Switcher and
//! `Meta+Shift+Q` Session Power Menu (embeddable inside `kora-daemon` or standalone).

#![forbid(unsafe_code)]

pub mod cli;
use std::time::{Duration, Instant};

use kora_draw::canvas::{CornerMaskTable, UiGlyph};
use kora_draw::font_cache::MappedFontSet;
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_draw::Rect;
use kora_ipc::OsdKind;
use kora_theme::palette::{KoraTheme, ThemeMode};
use kora_theme::paths::KoraPaths;
use kora_wl::{
    LayerAnchor, LayerKind, ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole,
    WaylandSurfaceApp,
};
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

    /// Exact duration until active OSD expires (`None` => `0 Hz` sleep).
    #[must_use]
    pub fn next_expiry(&self, now: Instant) -> Option<Duration> {
        self.active
            .as_ref()
            .map(|st| st.expires_at.saturating_duration_since(now))
    }

    /// Build the exact `kscreen-doctor` command for Pure KWin Display Switcher (`Meta+P`).
    #[must_use]
    pub fn display_switch_command(mode: DisplayMode) -> (&'static str, &'static [&'static str]) {
        match mode {
            DisplayMode::Mirror => (
                "kscreen-doctor",
                &["output.eDP-1.enable", "output.HDMI-A-1.enable"],
            ),
            DisplayMode::Extend => ("kscreen-doctor", &["output.HDMI-A-1.position.1920,0"]),
            DisplayMode::ExternalOnly => (
                "kscreen-doctor",
                &["output.eDP-1.disable", "output.HDMI-A-1.enable"],
            ),
            DisplayMode::InternalOnly => (
                "kscreen-doctor",
                &["output.eDP-1.enable", "output.HDMI-A-1.disable"],
            ),
        }
    }

    /// Build the session power action command (`Meta+Shift+Q` Session Power Menu).
    #[must_use]
    pub fn session_action_command(
        action: SessionAction,
    ) -> (&'static str, &'static [&'static str]) {
        match action {
            SessionAction::Lock => ("kora-lock", &["lock"]),
            SessionAction::Logout => ("loginctl", &["terminate-session", "self"]),
            SessionAction::Suspend => ("systemctl", &["suspend"]),
            SessionAction::Reboot => ("systemctl", &["reboot"]),
            SessionAction::Shutdown => ("systemctl", &["poweroff"]),
        }
    }
}

/// Live click-through Wayland HUD surface (`empty wl_input_region`, auto-exits freeing SHM).
pub struct OsdWaylandHud {
    kind: OsdKind,
    label: String,
    value: u8,
    muted: bool,
    expires_at: Instant,
    atlas: GlyphAtlas,
    corners: CornerMaskTable,
    theme: KoraTheme,
}

impl OsdWaylandHud {
    pub fn new(paths: &KoraPaths, kind: OsdKind, label: String, value: u8, muted: bool) -> Self {
        Self::new_with_theme(paths, kind, label, value, muted, KoraTheme::for_mode(ThemeMode::Dark))
    }

    pub fn new_with_theme(
        paths: &KoraPaths,
        kind: OsdKind,
        label: String,
        value: u8,
        muted: bool,
        theme: KoraTheme,
    ) -> Self {
        let fonts = MappedFontSet::load_or_discover(&paths.font_cache_file(), "Inter");
        Self {
            kind,
            label,
            value: value.min(100),
            muted,
            expires_at: Instant::now() + Duration::from_millis(1600),
            atlas: GlyphAtlas::new(fonts),
            corners: CornerMaskTable::new(),
            theme,
        }
    }

    #[must_use]
    pub fn surface_role() -> SurfaceRole {
        SurfaceRole::Layer {
            namespace: "kora-osd".into(),
            layer: LayerKind::Overlay,
            anchor: LayerAnchor::CENTERED,
            width: 268,
            height: 64,
            exclusive_zone: 0,
            exclusive_keyboard: false,
            click_through: true,
            request_blur: true,
        }
    }
}

impl WaylandSurfaceApp for OsdWaylandHud {
    fn on_event(&mut self, ev: SurfaceEvent, cmds: &mut Vec<SurfaceCommand>) {
        if matches!(ev, SurfaceEvent::Configured { .. }) {
            cmds.push(SurfaceCommand::Redraw);
        } else if matches!(ev, SurfaceEvent::CloseRequested) {
            cmds.push(SurfaceCommand::HideAndReleaseShm);
            cmds.push(SurfaceCommand::Exit);
        }
    }

    fn on_tick(&mut self, now: Instant, cmds: &mut Vec<SurfaceCommand>) {
        if now >= self.expires_at {
            cmds.push(SurfaceCommand::HideAndReleaseShm);
            cmds.push(SurfaceCommand::Exit);
        }
    }

    fn tick_interval(&self) -> Option<Duration> {
        Some(Duration::from_millis(200))
    }

    fn render(&mut self, slot: &mut ShmBufferSlot, width: u32, height: u32, scale_120: u32) -> bool {
        slot.ensure_size(width, height);
        let s = (scale_120.max(60) as f32) / 120.0;
        let sc = |v: i32| ((v as f32) * s).round() as i32;
        let (w, h) = (width as i32, height as i32);
        let mut canvas = slot.canvas(&self.corners);
        canvas.clear_rect(Rect::new(0, 0, w, h), [0, 0, 0, 0]);
        canvas.draw_elevated_pill(
            Rect::new(0, 0, w, h),
            sc(14),
            self.theme.popup_bg,
            Some(self.theme.specular_top),
            Some(self.theme.border),
        );
        let icon = match self.kind {
            OsdKind::Volume if self.muted => UiGlyph::Muted,
            OsdKind::Volume => UiGlyph::Volume,
            OsdKind::PowerProfile => UiGlyph::Power,
            OsdKind::CapsLock => UiGlyph::Lock,
            OsdKind::Brightness => UiGlyph::SparkleAi,
            OsdKind::KeyboardLayout | OsdKind::Custom => UiGlyph::Search,
        };
        let accent = if self.muted {
            self.theme.text_muted
        } else {
            self.theme.accent_start
        };
        canvas.draw_ui_glyph(icon, Rect::new(sc(16), sc(18), sc(24), sc(24)), accent);
        let text = if self.muted {
            format!("{} · Muted", self.label)
        } else {
            format!("{} · {}%", self.label, self.value)
        };
        canvas.draw_text_faded(
            &mut self.atlas,
            &text,
            sc(50),
            sc(28),
            (w - sc(66)).max(40),
            13.5 * s,
            self.theme.text_primary,
        );
        let bar_w = (w - sc(68)).max(40);
        canvas.draw_elevated_pill(
            Rect::new(sc(50), sc(38), bar_w, sc(8)),
            sc(4),
            self.theme.surface_2,
            None,
            None,
        );
        let fill_w = (bar_w * i32::from(self.value)) / 100;
        if fill_w > 0 && !self.muted {
            canvas.draw_elevated_pill(
                Rect::new(sc(50), sc(38), fill_w, sc(8)),
                sc(4),
                self.theme.accent_start,
                None,
                None,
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
    fn osd_allocates_when_shown_and_releases_shm_after_timeout() {
        let t0 = Instant::now();
        let mut osd = OsdController::new();
        osd.show(OsdKind::Volume, "Volume", 75, false, t0);
        assert!(osd.current().is_some());
        assert!(osd.shm.byte_len() > 0);

        osd.tick(t0 + Duration::from_secs(2));
        assert!(osd.current().is_none());
        assert_eq!(osd.shm.byte_len(), 0);

        assert_eq!(
            OsdController::session_action_command(SessionAction::Logout),
            ("loginctl", &["terminate-session", "self"][..])
        );
    }
}
