//! Live desktop control-center integrations for `KoraBar` (zero background polling;
//! event-driven / on-demand):
//! - PipeWire audio (`wpctl` volume/mute)
//! - MPRIS2 active media player title & playback control (`zbus`)
//! - Power Profiles (`net.hadess.PowerProfiles` / `tuned-ppd`)
//! - Portal Screen Color Picker (`org.freedesktop.portal.Screenshot::PickColor`)
//! - Fcitx5 IM status (`org.fcitx.Fcitx.Controller1::CurrentInputMethod`)
//! - StatusNotifierWatcher SNI tray fallback claim (`org.kde.StatusNotifierWatcher`)

use std::collections::HashMap;
use std::process::Command;

use anyhow::Result;
use zbus::blocking::connection::Builder;
use zbus::blocking::{Connection, Proxy};
use zbus::interface;
use zbus::zvariant::{OwnedObjectPath, Value};

/// Query current default audio sink `(volume_percent, muted)` via WirePlumber `wpctl`.
#[must_use]
pub fn query_pipewire_volume() -> Option<(u8, bool)> {
    let out = Command::new("wpctl")
        .args(["get-volume", "@DEFAULT_AUDIO_SINK@"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // Example: "Volume: 0.65" or "Volume: 0.65 [MUTED]"
    let muted = text.contains("MUTED");
    let num: f32 = text
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    Some(((num * 100.0).round().clamp(0.0, 150.0) as u8, muted))
}

/// Adjust PipeWire volume (`delta_pct`, e.g. `+5` or `-5`) asynchronously off the UI thread.
pub fn adjust_pipewire_volume(delta_pct: i8) {
    let arg = if delta_pct >= 0 {
        format!("{}%+", delta_pct)
    } else {
        format!("{}%-", delta_pct.unsigned_abs())
    };
    if let Ok(mut child) = Command::new("wpctl")
        .args(["set-volume", "-l", "1.0", "@DEFAULT_AUDIO_SINK@", &arg])
        .spawn()
    {
        let _ = std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// Toggle PipeWire default audio sink mute asynchronously off the UI thread.
pub fn toggle_pipewire_mute() {
    if let Ok(mut child) = Command::new("wpctl")
        .args(["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"])
        .spawn()
    {
        let _ = std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// Query the active MPRIS2 media player's currently playing track title using a reused
/// D-Bus session connection (zero per-tick socket creation/FD churn!).
#[must_use]
pub fn query_mpris_playing_title_on(conn: &Connection) -> Option<String> {
    let dbus = Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .ok()?;
    let names: Vec<String> = dbus.call("ListNames", &()).ok()?;
    for name in names
        .into_iter()
        .filter(|n| n.starts_with("org.mpris.MediaPlayer2."))
    {
        let Ok(player) = Proxy::new(
            conn,
            name.as_str(),
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2.Player",
        ) else {
            continue;
        };
        let status: String = player.get_property("PlaybackStatus").unwrap_or_default();
        if status != "Playing" {
            continue;
        }
        if let Ok(meta) = player.get_property::<HashMap<String, Value<'_>>>("Metadata") {
            let title = meta
                .get("xesam:title")
                .and_then(|v| String::try_from(v.clone()).ok())
                .unwrap_or_default();
            if !title.is_empty() {
                return Some(title);
            }
        }
    }
    None
}

/// Convenience wrapper for one-shot CLI queries.
#[must_use]
pub fn query_mpris_playing_title() -> Option<String> {
    let conn = Connection::session().ok()?;
    query_mpris_playing_title_on(&conn)
}

/// Query active system power profile (`power-saver`, `balanced`, `performance`).
#[must_use]
pub fn query_power_profile() -> Option<String> {
    let conn = Connection::system().ok()?;
    for (bus_name, path) in [
        ("org.freedesktop.UPower.PowerProfiles", "/org/freedesktop/UPower/PowerProfiles"),
        ("net.hadess.PowerProfiles", "/net/hadess/PowerProfiles"),
    ] {
        if let Ok(p) = Proxy::new(&conn, bus_name, path, bus_name) {
            if let Ok(active) = p.get_property::<String>("ActiveProfile") {
                return Some(active);
            }
        }
    }
    None
}

/// Set active power profile (`power-saver`, `balanced`, `performance`) across UPower or hadess.
pub fn set_power_profile(profile: &str) -> Result<()> {
    let conn = Connection::system()?;
    for (bus_name, path) in [
        (
            "org.freedesktop.UPower.PowerProfiles",
            "/org/freedesktop/UPower/PowerProfiles",
        ),
        ("net.hadess.PowerProfiles", "/net/hadess/PowerProfiles"),
    ] {
        if let Ok(p) = Proxy::new(&conn, bus_name, path, bus_name) {
            if p.set_property("ActiveProfile", profile).is_ok() {
                return Ok(());
            }
        }
    }
    anyhow::bail!("no PowerProfiles D-Bus service accepted ActiveProfile='{profile}'")
}

/// Query active Fcitx5 input method name (`pinyin`, `rime`, `keyboard-us`, etc.).
#[must_use]
pub fn query_fcitx5_im_badge() -> Option<&'static str> {
    let conn = Connection::session().ok()?;
    let p = Proxy::new(
        &conn,
        "org.fcitx.Fcitx5",
        "/controller",
        "org.fcitx.Fcitx.Controller1",
    )
    .ok()?;
    let im: String = p.call("CurrentInputMethod", &()).ok()?;
    let lower = im.to_ascii_lowercase();
    if lower.contains("pinyin") || lower.contains("rime") || lower.contains("wubi") {
        Some("中")
    } else {
        None
    }
}

/// Invoke `org.freedesktop.portal.Screenshot::PickColor` on demand (zero resident cost).
pub fn invoke_portal_pick_color() -> Result<OwnedObjectPath> {
    let conn = Connection::session()?;
    let p = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Screenshot",
    )?;
    let opts: HashMap<&str, Value<'_>> = HashMap::new();
    let handle: OwnedObjectPath = p.call("PickColor", &("", opts))?;
    Ok(handle)
}

/// Minimal fallback `org.kde.StatusNotifierWatcher` D-Bus service claimed automatically
/// under Pure KWin / Hyprland / Sway whenever no other SNI Watcher is running.
pub struct FallbackSniWatcher {
    items: std::sync::Mutex<Vec<String>>,
}

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl FallbackSniWatcher {
    fn register_status_notifier_item(&self, service: &str) {
        if let Ok(mut guard) = self.items.lock() {
            if !guard.iter().any(|s| s == service) {
                guard.push(service.to_string());
            }
        }
    }

    fn register_status_notifier_host(&self, _service: &str) {}

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.items.lock().map(|g| g.clone()).unwrap_or_default()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }
}

/// Attempt to claim `org.kde.StatusNotifierWatcher` if unowned (Pure KWin / Hyprland / Sway).
pub fn try_claim_sni_watcher() -> Option<Connection> {
    Builder::session()
        .ok()?
        .name("org.kde.StatusNotifierWatcher")
        .ok()?
        .serve_at(
            "/StatusNotifierWatcher",
            FallbackSniWatcher {
                items: std::sync::Mutex::new(Vec::new()),
            },
        )
        .ok()?
        .build()
        .ok()
}
