//! Real `org.freedesktop.login1.Manager` `PrepareForSleep` delay inhibitor (`OwnedFd`),
//! D-Bus suspend signal watcher, and live `ext_session_lock_v1` Wayland lock surface.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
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
use kora_wl::{
    probe_wayland_capabilities, ShmBufferSlot, SurfaceCommand, SurfaceEvent, SurfaceRole,
    WaylandSurfaceApp,
};
use zbus::blocking::{Connection, MessageIterator, Proxy};
use zbus::MatchRule;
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
        &(
            "sleep",
            "KoraLock",
            "Lock Wayland session before suspend",
            "delay",
        ),
    )?;
    Ok(fd)
}

/// Spawn a lightweight background watcher for `org.freedesktop.login1.Manager::PrepareForSleep`
/// and `org.freedesktop.login1.Session::Lock`.
///
/// Race-free suspend cycle:
/// 1. Holds a `delay` inhibitor FD while awake.
/// 2. On `PrepareForSleep(true)`: hands the inhibitor FD into `KoraLockWaylandApp` (which releases
///    it strictly inside `SurfaceEvent::SessionLocked`), or broadcasts `VaultLockAll` and drops the
///    FD immediately if headless so `systemd-logind` never stalls for `InhibitDelayMaxSec`!
/// 3. On `PrepareForSleep(false)` (resume): re-acquires a fresh `delay` inhibitor FD.
pub fn spawn_logind_sleep_watcher(paths: KoraPaths, running: Arc<AtomicBool>) {
    let Ok(conn) = Connection::system() else {
        return;
    };
    let Ok(rule_sleep) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.login1.Manager")
        .and_then(|b| b.member("PrepareForSleep"))
        .map(|b| b.build())
    else {
        return;
    };
    let Ok(iter) = MessageIterator::for_match_rule(rule_sleep, &conn, Some(16)) else {
        return;
    };
    let held_inhibitor = Arc::new(Mutex::new(acquire_logind_sleep_inhibitor().ok()));

    let _ = thread::Builder::new()
        .name("kora-lock-logind".into())
        .spawn(move || {
            let bus = KoraBusClient::new(paths.bus_socket(), "kora-lock");
            for msg in iter {
                if !running.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(msg) = msg else {
                    continue;
                };
                if let Ok(going_to_sleep) = msg.body().deserialize::<bool>() {
                    if going_to_sleep {
                        let inherited_fd = held_inhibitor
                            .lock()
                            .ok()
                            .and_then(|mut g| g.take());
                        if std::env::var_os("WAYLAND_DISPLAY").is_some()
                            && probe_wayland_capabilities()
                                .is_ok_and(|c| c.supports_session_lock())
                        {
                            let app = KoraLockWaylandApp::new_with_inhibitor(&paths, inherited_fd);
                            let _ = kora_wl::run_wayland_app(
                                KoraLockWaylandApp::surface_role(),
                                app,
                                None,
                            );
                        } else {
                            let mut m = SessionLockMachine::new();
                            m.begin_lock(&["primary".into()], Some(&bus));
                            drop(inherited_fd);
                        }
                    } else if let Ok(mut g) = held_inhibitor.lock() {
                        if g.is_none() {
                            *g = acquire_logind_sleep_inhibitor().ok();
                        }
                    }
                }
            }
        });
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
        let sleep_inhibitor = acquire_logind_sleep_inhibitor().ok();
        Self::new_with_inhibitor(paths, sleep_inhibitor)
    }

    pub fn new_with_inhibitor(paths: &KoraPaths, sleep_inhibitor: Option<OwnedFd>) -> Self {
        let fonts = MappedFontSet::load_or_discover(&paths.font_cache_file(), "Inter");
        let bus = KoraBusClient::new(paths.bus_socket(), "kora-lock");
        let username = std::env::var("USER").unwrap_or_else(|_| "root".into());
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
                cmds.push(SurfaceCommand::Redraw);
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

    fn render(&mut self, slot: &mut ShmBufferSlot, width: u32, height: u32, scale_120: u32) -> bool {
        slot.ensure_size(width, height);
        let s = (scale_120.max(60) as f32) / 120.0;
        let sc = |v: i32| ((v as f32) * s).round() as i32;
        let (w, h) = (width as i32, height as i32);
        let mut canvas = slot.canvas(&self.corners);
        let bg = kora_theme::palette::premul_argb8888(self.theme.surface_0);
        canvas.clear_rect(Rect::new(0, 0, w, h), bg);

        let card_w = sc(380).min((w - sc(24)).max(120));
        let card_h = sc(190).min((h - sc(24)).max(100));
        let cx = (w - card_w) / 2;
        let cy = (h - card_h) / 2;
        canvas.draw_elevated_pill(
            Rect::new(cx, cy, card_w, card_h),
            sc(16),
            self.theme.popup_bg,
            Some(self.theme.specular_top),
            Some(self.theme.border),
        );
        canvas.draw_ui_glyph(
            UiGlyph::Lock,
            Rect::new(cx + card_w / 2 - sc(14), cy + sc(20), sc(28), sc(28)),
            self.theme.accent_start,
        );
        canvas.draw_text_faded(
            &mut self.atlas,
            &self.username,
            cx + sc(28),
            cy + sc(78),
            (card_w - sc(56)).max(32),
            15.0 * s,
            self.theme.text_primary,
        );
        canvas.draw_elevated_pill(
            Rect::new(cx + sc(24), cy + sc(94), (card_w - sc(48)).max(32), sc(40)),
            sc(8),
            self.theme.surface_2,
            None,
            Some(self.theme.accent_start),
        );
        let mask = self.machine.password_input.display_text();
        canvas.draw_text_faded(
            &mut self.atlas,
            if mask.is_empty() {
                "Unlock password..."
            } else {
                &mask
            },
            cx + sc(36),
            cy + sc(120),
            (card_w - sc(72)).max(32),
            15.0 * s,
            self.theme.text_primary,
        );
        if self.machine.failed_attempts > 0 {
            let msg = format!("Incorrect password ({})", self.machine.failed_attempts);
            canvas.draw_text_faded(
                &mut self.atlas,
                &msg,
                cx + sc(28),
                cy + sc(164),
                (card_w - sc(56)).max(32),
                13.0 * s,
                self.theme.danger,
            );
        }
        slot.mark_damage(Rect::new(0, 0, w, h));
        true
    }
}
