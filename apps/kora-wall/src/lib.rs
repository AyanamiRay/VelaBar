//! KoraWall (`kora-wall` / `kwall`) — Pure-Wayland `Background` layer-shell wallpaper
//! engine with KDE KPackage bundle support, immediate decode-heap trimming, and automatic
//! OKLCH accent extraction & ecosystem IPC + GTK4/Qt bridge sync.

#![forbid(unsafe_code)]

pub mod cli;
pub mod wayland_app;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use kora_ipc::{BusMessage, KoraBusClient};
use kora_theme::bridge;
use kora_theme::i18n::Lang;
use kora_theme::palette::ThemeMode;
use kora_theme::wallpaper::{
    extract_oklch_palette_from_png, resolve_wallpaper_uri_or_kpackage, ExtractedPalette,
};

/// Resolve a wallpaper path (file or KDE KPackage directory), extract WCAG AA OKLCH accent,
/// trim decode heap immediately, sync non-destructive GTK4 accent bridge, and broadcast via IPC.
pub fn apply_wallpaper_and_sync(
    raw_target: &str,
    theme_mode: ThemeMode,
    lang: Lang,
    config_home: &Path,
    bus: Option<&KoraBusClient>,
) -> Result<(PathBuf, ExtractedPalette)> {
    let dark = theme_mode != ThemeMode::Light;
    let resolved = resolve_wallpaper_uri_or_kpackage(raw_target, dark)
        .with_context(|| format!("could not resolve wallpaper '{raw_target}'"))?;
    let bg = if dark { [17, 21, 28] } else { [243, 246, 250] };
    let palette = extract_oklch_palette_from_png(&resolved, dark, bg)?;
    // Immediately free transient PNG decode heap back to kernel
    kora_sys::trim_allocator();

    let mut theme = kora_theme::palette::KoraTheme::for_mode(theme_mode);
    theme.accent_start = palette.accent_start;
    theme.accent_end = palette.accent_end;
    let _ = bridge::apply_third_party_bridge(config_home, &theme);

    if let Some(c) = bus {
        let _ = c.send(BusMessage::AppearanceSync {
            theme: theme_mode,
            theme_name: theme.name.clone(),
            lang,
            accent_start: palette.accent_start,
            accent_end: palette.accent_end,
        });
    }
    Ok((resolved, palette))
}
