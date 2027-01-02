//! Real KDE `org.kde.KWin.ScreenShot2`, Freedesktop `org.freedesktop.portal.Screenshot`,
//! and `grim` / `spectacle` Wayland capture bridges for `KoraShot`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, Value};

use crate::{CaptureBackend, CaptureImage};

/// Request an interactive or fullscreen screenshot via `org.freedesktop.portal.Screenshot`
/// (universal Wayland Portal fallback across KDE, Hyprland, Sway, GNOME).
pub fn request_portal_screenshot(interactive: bool) -> Result<OwnedObjectPath> {
    let conn = Connection::session()?;
    let proxy = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Screenshot",
    )?;
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    opts.insert("interactive", Value::Bool(interactive));
    opts.insert("modal", Value::Bool(true));
    let handle: OwnedObjectPath = proxy.call("Screenshot", &("", opts))?;
    Ok(handle)
}

/// Probe whether KWin's restricted `org.kde.KWin.ScreenShot2` D-Bus interface is active.
#[must_use]
pub fn probe_kwin_screenshot2_available() -> bool {
    let Ok(conn) = Connection::session() else {
        return false;
    };
    Proxy::new(
        &conn,
        "org.kde.KWin",
        "/org/kde/KWin/ScreenShot2",
        "org.kde.KWin.ScreenShot2",
    )
    .and_then(|p| p.get_property::<u32>("Version"))
    .is_ok()
}

/// Attempt a real live Wayland screen capture into memory using private `XDG_RUNTIME_DIR` tmpfs,
/// cleaning up the staging file immediately before returning.
pub fn capture_live_screen(backend: CaptureBackend) -> Result<CaptureImage> {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        bail!("WAYLAND_DISPLAY is not set");
    }
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let staging = runtime_dir.join(format!(
        "kora-shot-{}-{nanos}.png",
        std::process::id()
    ));

    let candidates: &[(&str, &[&str])] = match backend {
        CaptureBackend::WlrootsScreencopy => &[("grim", &[]), ("spectacle", &["-b", "-n", "-o"])],
        CaptureBackend::KwinScreenShot2 => &[("spectacle", &["-b", "-n", "-o"]), ("grim", &[])],
        CaptureBackend::XdgPortalScreenshot => &[
            ("grim", &[]),
            ("spectacle", &["-b", "-n", "-o"]),
            ("gnome-screenshot", &["-f"]),
        ],
    };

    for (prog, prefix_args) in candidates {
        let mut cmd = Command::new(prog);
        cmd.args(*prefix_args).arg(&staging);
        if let Ok(status) = cmd.status() {
            if status.success() && staging.is_file() {
                let loaded = load_png_capture(&staging);
                let _ = std::fs::remove_file(&staging);
                return loaded;
            }
        }
        let _ = std::fs::remove_file(&staging);
    }
    bail!("no native Wayland screenshot helper succeeded; using in-memory fallback")
}

/// Decode a PNG screenshot file into a normalized RGBA8888 [`CaptureImage`].
pub fn load_png_capture(path: &Path) -> Result<CaptureImage> {
    let file = std::fs::File::open(path)?;
    let mut dec = png::Decoder::new(file);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf)?;
    let bytes = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => bytes
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::Grayscale => bytes.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::GrayscaleAlpha => bytes
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Indexed => bail!("unexpected unexpanded indexed PNG"),
    };
    Ok(CaptureImage {
        width: info.width,
        height: info.height,
        rgba,
    })
}

/// Standard RFC 4648 base64 encoder for PNG clipboard & vision IPC payloads.
#[must_use]
pub fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}
