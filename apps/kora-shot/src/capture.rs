//! Real KDE `org.kde.KWin.ScreenShot2` and Freedesktop `org.freedesktop.portal.Screenshot`
//! D-Bus capture bridges for `KoraShot`.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Result;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, Value};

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
    Proxy::new(&conn, "org.kde.KWin", "/org/kde/KWin/ScreenShot2", "org.kde.KWin.ScreenShot2")
        .and_then(|p| p.get_property::<u32>("Version"))
        .is_ok()
}

/// Decode a PNG screenshot file (e.g. from Portal URI or `grim`) into a [`crate::CaptureImage`].
pub fn load_png_capture(path: &PathBuf) -> Result<crate::CaptureImage> {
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
            .chunks_exact(3)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        _ => bytes.to_vec(),
    };
    Ok(crate::CaptureImage {
        width: info.width,
        height: info.height,
        rgba,
    })
}
