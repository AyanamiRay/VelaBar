//! KoraCtl (`kora` / `kctl`) + 3-in-1 `kora daemon` (`KoraBusHub` + `KoraNotify` D-Bus +
//! `KoraOSD` + `KoraClip`) and live KDE Plasma 6 Progressive / Pure-KWin migration engine.

#![forbid(unsafe_code)]

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use kora_clip::ClipboardStore;
use kora_ipc::{BusMessage, KoraBusHub};
use kora_notify::{NotificationCenter, NotifyWaylandToast, Urgency};
use kora_osd::{OsdController, OsdWaylandHud};
use kora_theme::bridge;
use kora_theme::palette::{KoraTheme, ThemeMode};
use kora_theme::paths::KoraPaths;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KdeSwitchMode {
    Progressive,
    PureKwin,
}

/// 3-in-1 resident desktop services daemon hosting `KoraBusHub`, `KoraNotify` (with live
/// `org.freedesktop.Notifications` D-Bus registration when a session bus exists), `KoraOSD`,
/// and `KoraClip` inside one process (`~3-4 MiB` total RSS, `0 SHM` when hidden!).
pub struct KoraDaemon {
    pub hub: KoraBusHub,
    pub notify: Arc<Mutex<NotificationCenter>>,
    pub osd: OsdController,
    pub clip: ClipboardStore,
    toast_active: Arc<AtomicBool>,
    osd_active: Arc<AtomicBool>,
    _dbus_conn: Option<zbus::blocking::Connection>,
}

impl KoraDaemon {
    pub fn start(socket_path: &Path) -> Result<Self> {
        let hub = KoraBusHub::bind(socket_path)?;
        let notify = Arc::new(Mutex::new(NotificationCenter::new()));
        let dbus_conn = kora_notify::dbus::register_notifications_dbus(Arc::clone(&notify)).ok();
        Ok(Self {
            hub,
            notify,
            osd: OsdController::new(),
            clip: ClipboardStore::new(),
            toast_active: Arc::new(AtomicBool::new(false)),
            osd_active: Arc::new(AtomicBool::new(false)),
            _dbus_conn: dbus_conn,
        })
    }

    /// Exact timeout until the next notification or OSD expiry (`None` => `0 Hz` infinite `poll()`!).
    #[must_use]
    pub fn next_wakeup_timeout(&self, now: Instant) -> Option<Duration> {
        let n_exp = self.notify.lock().ok().and_then(|n| n.next_expiry(now));
        let o_exp = self.osd.next_expiry(now);
        match (n_exp, o_exp) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn resolve_active_theme(&self, paths: &KoraPaths) -> KoraTheme {
        let st = self.hub.state_snapshot();
        let name = if st.theme_name.trim().is_empty() {
            match st.theme {
                ThemeMode::Light => "kora_light",
                ThemeMode::Dark | ThemeMode::Auto => "kora_dark",
            }
        } else {
            &st.theme_name
        };
        KoraTheme::resolve(name, &paths.themes_dir(), false, 92, false)
    }

    fn spawn_toast_if_wayland(&self, item: kora_notify::NotificationItem) {
        if std::env::var_os("WAYLAND_DISPLAY").is_none()
            || self.toast_active.swap(true, Ordering::SeqCst)
        {
            return;
        }
        let flag = Arc::clone(&self.toast_active);
        let Ok(paths) = KoraPaths::discover() else {
            flag.store(false, Ordering::SeqCst);
            return;
        };
        let theme = self.resolve_active_theme(&paths);
        let max_ms = if item.expire_timeout_ms == 0 {
            5200
        } else {
            u64::from(item.expire_timeout_ms) + 300
        };
        let _ = std::thread::Builder::new()
            .name("kora-notify-toast".into())
            .spawn(move || {
                let app = NotifyWaylandToast::new(&paths, item, theme);
                let _ = kora_wl::run_wayland_app(
                    NotifyWaylandToast::surface_role(),
                    app,
                    Some(Duration::from_millis(max_ms)),
                );
                flag.store(false, Ordering::SeqCst);
            });
    }

    fn spawn_osd_if_wayland(&self, kind: kora_ipc::OsdKind, label: String, value: u8, muted: bool) {
        if std::env::var_os("WAYLAND_DISPLAY").is_none()
            || self.osd_active.swap(true, Ordering::SeqCst)
        {
            return;
        }
        let flag = Arc::clone(&self.osd_active);
        let Ok(paths) = KoraPaths::discover() else {
            flag.store(false, Ordering::SeqCst);
            return;
        };
        let theme = self.resolve_active_theme(&paths);
        let _ = std::thread::Builder::new()
            .name("kora-osd-hud".into())
            .spawn(move || {
                let app = OsdWaylandHud::new_with_theme(&paths, kind, label, value, muted, theme);
                let _ = kora_wl::run_wayland_app(
                    OsdWaylandHud::surface_role(),
                    app,
                    Some(Duration::from_millis(1650)),
                );
                flag.store(false, Ordering::SeqCst);
            });
    }

    /// Process one non-blocking tick of the unified daemon (IPC dispatch + popup timeouts).
    pub fn tick(&mut self, now: Instant) -> bool {
        let (msgs, shutdown) = self.hub.poll_once();
        for env in msgs {
            match env.message {
                BusMessage::ScreencastState { active, .. } => {
                    if let Ok(mut n) = self.notify.lock() {
                        n.screencast_active = active;
                    }
                }
                BusMessage::VaultLockAll { .. } => {
                    self.clip.clear_and_zeroize();
                }
                BusMessage::AlertNotify {
                    summary, body, ..
                } => {
                    let spawned = self.notify.lock().ok().and_then(|mut n| {
                        let (_, shown) =
                            n.notify(&env.sender, summary, &body, Urgency::Normal, 5000, now);
                        shown.then(|| n.active_items().pop()).flatten()
                    });
                    if let Some(item) = spawned {
                        self.spawn_toast_if_wayland(item);
                    }
                }
                BusMessage::CommandFinished {
                    command,
                    exit_code,
                    duration_secs,
                    ..
                } => {
                    let urg = if exit_code == 0 {
                        Urgency::Normal
                    } else {
                        Urgency::Critical
                    };
                    let body = format!("exit={exit_code} ({duration_secs}s)");
                    let spawned = self.notify.lock().ok().and_then(|mut n| {
                        let (_, shown) = n.notify("kora-shell", command, &body, urg, 6000, now);
                        shown.then(|| n.active_items().pop()).flatten()
                    });
                    if let Some(item) = spawned {
                        self.spawn_toast_if_wayland(item);
                    }
                }
                BusMessage::OsdShow {
                    kind,
                    label,
                    value,
                    muted,
                } => {
                    self.osd.show(kind, label.clone(), value, muted, now);
                    self.spawn_osd_if_wayland(kind, label, value, muted);
                }
                BusMessage::ClipboardPush {
                    mime,
                    label,
                    payload_b64,
                } => {
                    if mime.starts_with("image/") {
                        let png_bytes = decode_base64(&payload_b64)
                            .unwrap_or_else(|| payload_b64.into_bytes());
                        self.clip.push_png(label, png_bytes);
                    } else {
                        self.clip.push_text(&payload_b64, &[&mime], false);
                    }
                }
                _ => {}
            }
        }
        if let Ok(mut n) = self.notify.lock() {
            n.tick_expire(now);
        }
        self.osd.tick(now);
        shutdown
    }
}

/// Apply KDE Plasma 6 integration: non-destructive GTK4/Qt accent bridge + optional live
/// `systemctl --user` / `kwriteconfig6` execution when `apply_system == true`.
pub fn apply_kde_switch(
    home_dir: &Path,
    mode: KdeSwitchMode,
    theme_mode: ThemeMode,
    apply_system: bool,
) -> Result<Vec<String>> {
    let theme = KoraTheme::for_mode(theme_mode);
    bridge::apply_third_party_bridge(home_dir, &theme)?;
    let mut actions = vec![format!(
        "Synced non-destructive GTK4/Qt accent bridge ({})",
        theme.name
    )];

    match mode {
        KdeSwitchMode::Progressive => {
            if apply_system {
                let _ = run_cmd("systemctl", &["--user", "enable", "--now", "kora-desktop.target"]);
                actions.push("Enabled kora-desktop.target alongside KDE plasmashell (progressive mode).".into());
            } else {
                actions.push("Dry-run: pass --apply to run `systemctl --user enable --now kora-desktop.target`.".into());
            }
        }
        KdeSwitchMode::PureKwin => {
            let masked = [
                "plasma-plasmashell.service",
                "plasma-krunner.service",
                "plasma-polkit-agent.service",
            ];
            if apply_system {
                let mut mask_args = vec!["--user", "mask"];
                mask_args.extend_from_slice(&masked);
                let _ = run_cmd("systemctl", &mask_args);
                let _ = run_cmd(
                    "kwriteconfig6",
                    &["--file", "kscreenlockerrc", "--group", "Daemon", "--key", "Autolock", "false"],
                );
                let _ = run_cmd(
                    "kwriteconfig6",
                    &["--file", "kscreenlockerrc", "--group", "Daemon", "--key", "LockOnResume", "false"],
                );
                let _ = run_cmd("systemctl", &["--user", "enable", "--now", "kora-desktop.target"]);
                actions.push("Applied Pure KWin mode: masked Plasma shell services, disabled kscreenlocker auto-lock, enabled kora-desktop.target.".into());
            } else {
                actions.push("Dry-run Pure KWin plan (pass --apply to execute): mask plasma-plasmashell/krunner/polkit-agent, disable kscreenlocker Autolock via kwriteconfig6, enable kora-desktop.target.".into());
            }
        }
    }
    Ok(actions)
}

/// Cleanly restore KDE Plasma 6 defaults and remove Kora's GTK4 `@import` line.
pub fn restore_kde_defaults(home_dir: &Path, apply_system: bool) -> Result<Vec<String>> {
    bridge::restore_third_party_bridge(home_dir)?;
    let mut actions = vec![
        "Removed Kora managed @import from ~/.config/gtk-4.0/gtk.css (user styles preserved).".into(),
    ];
    if apply_system {
        let _ = run_cmd("systemctl", &["--user", "disable", "--now", "kora-desktop.target"]);
        let _ = run_cmd(
            "systemctl",
            &[
                "--user",
                "unmask",
                "plasma-plasmashell.service",
                "plasma-krunner.service",
                "plasma-polkit-agent.service",
            ],
        );
        let _ = run_cmd(
            "kwriteconfig6",
            &["--file", "kscreenlockerrc", "--group", "Daemon", "--key", "Autolock", "true"],
        );
        let _ = run_cmd("systemctl", &["--user", "start", "plasma-plasmashell.service"]);
        actions.push("Restored KDE Plasma 6 user services and kscreenlocker defaults.".into());
    } else {
        actions.push("Dry-run: pass --apply to unmask & restart plasma-plasmashell.service.".into());
    }
    Ok(actions)
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if clean.is_empty() || !clean.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let c = if chunk[2] == b'=' { 0 } else { val(chunk[2])? };
        let d = if chunk[3] == b'=' { 0 } else { val(chunk[3])? };
        let n = (u32::from(a) << 18) | (u32::from(b) << 12) | (u32::from(c) << 6) | u32::from(d);
        out.push(((n >> 16) & 0xFF) as u8);
        if chunk[2] != b'=' {
            out.push(((n >> 8) & 0xFF) as u8);
        }
        if chunk[3] != b'=' {
            out.push((n & 0xFF) as u8);
        }
    }
    Some(out)
}

fn run_cmd(prog: &str, args: &[&str]) -> bool {
    Command::new(prog)
        .args(args)
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kora_ipc::KoraBusClient;
    use std::time::Duration;

    #[test]
    fn three_in_one_daemon_routes_ipc_to_notify_osd_and_clip_and_clears_on_lock() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("daemon.sock");
        let mut daemon = KoraDaemon::start(&sock).unwrap();

        let sock_c = sock.clone();
        let sender = std::thread::spawn(move || {
            let c = KoraBusClient::new(&sock_c, "kora-ctl");
            c.send(BusMessage::ClipboardPush {
                mime: "text/plain".into(),
                label: "note".into(),
                payload_b64: "hello clipboard".into(),
            })
            .unwrap();
            c.send(BusMessage::OsdShow {
                kind: kora_ipc::OsdKind::Volume,
                label: "Volume".into(),
                value: 80,
                muted: false,
            })
            .unwrap();
            c.send(BusMessage::VaultLockAll {
                reason: "test_lock".into(),
            })
            .unwrap();
        });

        let now = Instant::now();
        for _ in 0..40 {
            daemon.tick(now);
            if sender.is_finished() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        sender.join().unwrap();

        assert!(daemon.clip.entries().is_empty());
        assert!(daemon.osd.current().is_some());
        daemon.tick(now + Duration::from_secs(3));
        assert!(daemon.osd.current().is_none());
        assert_eq!(daemon.osd.shm.byte_len(), 0);

        // Verify base64 PNG decoding into binary PNG magic header `\x89PNG`
        assert_eq!(decode_base64("iVBORw==").as_deref(), Some(&b"\x89PNG"[..]));
    }
}
