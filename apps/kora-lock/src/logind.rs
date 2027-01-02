//! Real `org.freedesktop.login1.Manager` sleep delay inhibitor (`OwnedFd`) & live
//! `ext_session_lock_v1` Wayland lock surface wired to `SessionLockMachine` + `klk-sys`.

use std::time::Duration;

use anyhow::Result;
use kora_draw::canvas::{CornerMaskTable, UiGlyph};
use kora_draw::font_cache::MappedFontSet;
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_draw::Rect;
use kora_input::InputAction;
use kora_ipc::KoraBusClient;
use kora_theme::palette::{KoraTheme, ThemeMode};
use kora_theme::paths::KoraPaths;
use kora_wl::{ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole, WaylandSurfaceApp};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedFd;

use crate::SessionLockMachine;

/// Acquire a real `systemd-logind` `PrepareForSleep` delay inhibitor file descriptor.
/// Holding this `OwnedFd` delays system suspend until `KoraLock` confirms `ext_session_lock_v1::locked`!
pub fn acquire_logind_sleep_inhibitor() -> Result<OwnedFd> {
    let conn = Connection::system()?;
    let proxy = Proxy::new(
        &conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )?;
    let fd: OwnedFd = proxy.call(
        "Inhibit",
        &("sleep", "KoraLock", "Lock Wayland session before suspend", "delay"),
    )?;
    Ok(fd)
}

/// Live Wayland `ext_session_lock_v1` screen locker app.
pub struct KoraLockWaylandApp {
    pub machine: SessionLockMachine,
    sleep_inhibitor: Option<OwnedFd>,
    username: String,
    atlas: GlyphAtlas,
    corners: CornerMaskTable,
    theme: KoraTheme,
    bus: KoraBusClient,
}

impl KoraLockWaylandApp {
    pub fn new(paths: &KoraPaths) -> Self {
        let fonts = MappedFontSet::load_or_discover(&paths.font_cache_file(), "Inter");
        let bus = KoraBusClient::new(paths.bus_socket(), "kora-lock");
        let username = std::env::var("USER").unwrap_or_else(|_| "root".into());
        let sleep_inhibitor = acquire_logind_sleep_inhibitor().ok();
        let mut machine = SessionLockMachine::new();
        machine.begin_lock(&["primary".into()], Some(&bus));

        Self {
            machine,
            sleep_inhibitor,
            username,
            atlas: GlyphAtlas::new(fonts),
            corners: CornerMaskTable::new(),
            theme: KoraTheme::for_mode(ThemeMode::Dark),
            bus,
        }
    }

    #[must_use]
    pub fn surface_role() -> SurfaceRole {
        SurfaceRole::SessionLock
    }
}

impl WaylandSurfaceApp for KoraLockWaylandApp {
    fn on_event(&mut self, ev: SurfaceEvent, cmds: &mut Vec<SurfaceCommand>) {
        match ev {
            SurfaceEvent::SessionLocked => {
                // CRITICAL RACE PROTECTION: release logind sleep inhibitor ONLY AFTER compositor locked!
                self.machine.on_compositor_locked_event();
                self.sleep_inhibitor = None;
                cmds.push(SurfaceCommand::Redraw);
            }
            SurfaceEvent::OutputAdded { id } => {
                self.machine.on_output_hotplugged(format!("wl_output-{id}"));
            }
            SurfaceEvent::Key { event, .. } => match self.machine.password_input.handle_key(event) {
                InputAction::Submit => {
                    if self
                        .machine
                        .try_unlock_with_password(&self.username, Some(&self.bus))
                    {
                        cmds.push(SurfaceCommand::UnlockSession);
                    } else {
                        cmds.push(SurfaceCommand::Redraw);
                    }
                }
                InputAction::Changed => cmds.push(SurfaceCommand::Redraw),
                _ => {}
            },
            SurfaceEvent::SessionLockFinished => cmds.push(SurfaceCommand::Exit),
            _ => {}
        }
    }

    fn tick_interval(&self) -> Option<Duration> {
        None
    }

    fn render(&mut self, slot: &mut ShmBufferSlot, width: u32, height: u32, _scale_120: u32) -> bool {
        slot.ensure_size(width, height);
        let (w, h) = (width as i32, height as i32);
        let mut canvas = slot.canvas(&self.corners);
        let bg = kora_theme::palette::premul_argb8888(self.theme.surface_0);
        canvas.clear_rect(Rect::new(0, 0, w, h), bg);

        let card_w = 380;
        let card_h = 190;
        let cx = (w - card_w) / 2;
        let cy = (h - card_h) / 2;
        canvas.draw_elevated_pill(
            Rect::new(cx, cy, card_w, card_h),
            16,
            self.theme.popup_bg,
            Some(self.theme.specular_top),
            Some(self.theme.border),
        );
        canvas.draw_ui_glyph(
            UiGlyph::Lock,
            Rect::new(cx + card_w / 2 - 14, cy + 20, 28, 28),
            self.theme.accent_start,
        );
        canvas.draw_text_faded(
            &mut self.atlas,
            &self.username,
            cx + 28,
            cy + 78,
            card_w - 56,
            15.0,
            self.theme.text_primary,
        );
        canvas.draw_elevated_pill(
            Rect::new(cx + 24, cy + 94, card_w - 48, 40),
            8,
            self.theme.surface_2,
            None,
            Some(self.theme.accent_start),
        );
        let mask = self.machine.password_input.display_text();
        canvas.draw_text_faded(
            &mut self.atlas,
            if mask.is_empty() { "Unlock password..." } else { &mask },
            cx + 36,
            cy + 120,
            card_w - 72,
            15.0,
            self.theme.text_primary,
        );
        if self.machine.failed_attempts > 0 {
            let msg = format!("Incorrect password ({})", self.machine.failed_attempts);
            canvas.draw_text_faded(
                &mut self.atlas,
                &msg,
                cx + 28,
                cy + 164,
                card_w - 56,
                13.0,
                self.theme.danger,
            );
        }
        true
    }
}
