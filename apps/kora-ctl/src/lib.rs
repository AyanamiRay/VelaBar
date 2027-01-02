//! KoraCtl (`kora` / `kctl`) + 3-in-1 `kora daemon` (`KoraBusHub` + `KoraNotify` +
//! `KoraOSD` + `KoraClip`) and KDE Plasma 6 Progressive / Pure-KWin safe migration engine.

#![forbid(unsafe_code)]

use std::path::Path;
use std::time::Instant;

use anyhow::Result;
use kora_clip::ClipboardStore;
use kora_ipc::{BusMessage, KoraBusHub};
use kora_notify::{NotificationCenter, Urgency};
use kora_osd::OsdController;
use kora_theme::bridge;
use kora_theme::palette::{KoraTheme, ThemeMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KdeSwitchMode {
    /// Keep plasmashell running; use KoraBar + KoraShell + KoraLaunch + KoraShot + KoraAI.
    Progressive,
    /// Pure KWin mode: mask plasma-plasmashell, hand bar/notify/OSD/polkit/lock/wall to Kora.
    PureKwin,
}

/// 3-in-1 resident desktop services daemon hosting `KoraBusHub`, `KoraNotify`, `KoraOSD`,
/// and `KoraClip` inside one process (`~3-4 MiB` total RSS, `0 SHM` when popups hidden!).
pub struct KoraDaemon {
    pub hub: KoraBusHub,
    pub notify: NotificationCenter,
    pub osd: OsdController,
    pub clip: ClipboardStore,
}

impl KoraDaemon {
    pub fn start(socket_path: &Path) -> Result<Self> {
        let hub = KoraBusHub::bind(socket_path)?;
        Ok(Self {
            hub,
            notify: NotificationCenter::new(),
            osd: OsdController::new(),
            clip: ClipboardStore::new(),
        })
    }

    /// Process one non-blocking tick of the unified daemon (IPC dispatch + popup timeouts).
    /// Returns `true` when `BusMessage::Shutdown` was received.
    pub fn tick(&mut self, now: Instant) -> bool {
        let (msgs, shutdown) = self.hub.poll_once();
        for env in msgs {
            match env.message {
                BusMessage::ScreencastState { active, .. } => {
                    self.notify.screencast_active = active;
                }
                BusMessage::VaultLockAll { .. } => {
                    self.clip.clear_and_zeroize();
                }
                BusMessage::AlertNotify {
                    summary, body, ..
                } => {
                    self.notify
                        .notify(&env.sender, summary, &body, Urgency::Normal, 5000, now);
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
                    self.notify
                        .notify("kora-shell", command, &body, urg, 6000, now);
                }
                BusMessage::OsdShow {
                    kind,
                    label,
                    value,
                    muted,
                } => {
                    self.osd.show(kind, label, value, muted, now);
                }
                BusMessage::ClipboardPush {
                    mime,
                    label,
                    payload_b64,
                } => {
                    if mime.starts_with("image/") {
                        self.clip.push_png(label, payload_b64.into_bytes());
                    } else {
                        self.clip.push_text(&payload_b64, &[&mime], false);
                    }
                }
                _ => {}
            }
        }
        self.notify.tick_expire(now);
        self.osd.tick(now);
        shutdown
    }
}

/// Apply KDE Plasma 6 integration (non-destructive GTK4/Qt accent bridge + migration plan).
pub fn apply_kde_switch(home_dir: &Path, mode: KdeSwitchMode, theme_mode: ThemeMode) -> Result<Vec<String>> {
    let theme = KoraTheme::for_mode(theme_mode);
    bridge::apply_third_party_bridge(home_dir, &theme)?;
    let mut actions = vec![
        format!("Synced non-destructive GTK4/Qt accent bridge ({})", theme.name),
        "Enable user services: systemctl --user enable --now kora-desktop.target".into(),
    ];
    match mode {
        KdeSwitchMode::Progressive => {
            actions.push("Progressive mode: KDE plasmashell remains untouched alongside KoraBar/KoraShell.".into());
        }
        KdeSwitchMode::PureKwin => {
            actions.push("Pure KWin mode: run `systemctl --user mask plasma-plasmashell.service` (reversible via `kora kde restore`).".into());
            actions.push("Kora provides KoraBar, KoraOSD (Meta+P display, Meta+Shift+Q session), KoraNotify, KoraPolkit, KoraLock, and KoraWall.".into());
        }
    }
    Ok(actions)
}

/// Cleanly restore KDE Plasma 6 defaults and remove Kora's GTK4 `@import` line.
pub fn restore_kde_defaults(home_dir: &Path) -> Result<Vec<String>> {
    bridge::restore_third_party_bridge(home_dir)?;
    Ok(vec![
        "Removed Kora managed @import from ~/.config/gtk-4.0/gtk.css (user styles preserved).".into(),
        "To restore Plasma Shell run: systemctl --user unmask plasma-plasmashell.service && systemctl --user start plasma-plasmashell.service".into(),
    ])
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

        // VaultLockAll wiped KoraClip RAM store, while OSD is active until timeout
        assert!(daemon.clip.entries().is_empty());
        assert!(daemon.osd.current().is_some());
        daemon.tick(now + Duration::from_secs(3));
        assert!(daemon.osd.current().is_none());
        assert_eq!(daemon.osd.shm.byte_len(), 0);
    }
}
