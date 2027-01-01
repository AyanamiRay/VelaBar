//! Color themes for `smooth-panel` — built-in palettes, custom user TOML themes
//! (`~/.config/smooth-panel/themes/<name>.toml`), and per-color hex overrides.

use std::path::Path;

use sp_core::settings::{PanelConfig, BUILTIN_THEMES};
use tiny_skia::Color;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub name: String,
    pub bar_bg: [u8; 4],
    pub bar_border: [u8; 4],
    pub surface: [u8; 4],
    pub surface_hover: [u8; 4],
    pub surface_active: [u8; 4],
    pub accent_start: [u8; 4],
    pub accent_end: [u8; 4],
    pub text_primary: [u8; 4],
    pub text_muted: [u8; 4],
    pub text_on_accent: [u8; 4],
    pub urgent: [u8; 4],
    pub ok: [u8; 4],
    pub warn: [u8; 4],
    pub danger: [u8; 4],
    pub popup_bg: [u8; 4],
    pub popup_border: [u8; 4],
    pub separator: [u8; 4],
}

impl Theme {
    /// Load a built-in theme by name (falls back to `smooth-dark`).
    #[must_use]
    pub fn by_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "smooth-light" | "light" => Self::smooth_light(),
            "nord" => Self::nord(),
            "catppuccin" => Self::catppuccin(),
            "debian-slate" | "debian" => Self::debian_slate(),
            _ => Self::smooth_dark(),
        }
    }

    /// Resolve a theme from `PanelConfig`, checking `~/.config/smooth-panel/themes/<name>.toml`
    /// first for custom themes, then built-ins, and finally applying individual hex overrides.
    #[must_use]
    pub fn resolve(config: &PanelConfig, themes_dir: &Path) -> Self {
        let trimmed = config.theme.trim();
        let mut theme = Self::load_custom_file(themes_dir, trimmed)
            .unwrap_or_else(|| Self::by_name(trimmed));

        if let Some(c) = parse_hex_rgba(&config.accent_start_override) {
            theme.accent_start = c;
        }
        if let Some(c) = parse_hex_rgba(&config.accent_end_override) {
            theme.accent_end = c;
        }
        if let Some(c) = parse_hex_rgba(&config.bar_bg_override) {
            theme.bar_bg = c;
        }
        theme
    }

    /// Load a custom theme TOML file from `themes_dir/<name>.toml`.
    /// Any unspecified color keys inherit cleanly from `base` (or `smooth-dark`).
    #[must_use]
    pub fn load_custom_file(themes_dir: &Path, name: &str) -> Option<Self> {
        if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
            return None;
        }
        let path = themes_dir.join(format!("{name}.toml"));
        let raw = std::fs::read_to_string(path).ok()?;
        Self::from_toml_str(name, &raw)
    }

    /// Parse a theme TOML string, inheriting missing colors from optional `base` theme.
    #[must_use]
    pub fn from_toml_str(name: &str, raw: &str) -> Option<Self> {
        let table: toml::Table = toml::from_str(raw).ok()?;
        let base_name = table
            .get("base")
            .and_then(toml::Value::as_str)
            .unwrap_or("smooth-dark");
        let mut t = Self::by_name(base_name);
        t.name = table
            .get("name")
            .and_then(toml::Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(name)
            .to_string();

        let apply = |key: &str, slot: &mut [u8; 4]| {
            if let Some(hex) = table.get(key).and_then(toml::Value::as_str) {
                if let Some(rgba) = parse_hex_rgba(hex) {
                    *slot = rgba;
                }
            }
        };
        apply("bar_bg", &mut t.bar_bg);
        apply("bar_border", &mut t.bar_border);
        apply("surface", &mut t.surface);
        apply("surface_hover", &mut t.surface_hover);
        apply("surface_active", &mut t.surface_active);
        apply("accent_start", &mut t.accent_start);
        apply("accent_end", &mut t.accent_end);
        apply("text_primary", &mut t.text_primary);
        apply("text_muted", &mut t.text_muted);
        apply("text_on_accent", &mut t.text_on_accent);
        apply("urgent", &mut t.urgent);
        apply("ok", &mut t.ok);
        apply("warn", &mut t.warn);
        apply("danger", &mut t.danger);
        apply("popup_bg", &mut t.popup_bg);
        apply("popup_border", &mut t.popup_border);
        apply("separator", &mut t.separator);
        Some(t)
    }

    /// List all built-in + user custom theme names discovered in `themes_dir`.
    #[must_use]
    pub fn list_available(themes_dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = BUILTIN_THEMES.iter().map(|s| (*s).to_string()).collect();
        if let Ok(entries) = std::fs::read_dir(themes_dir) {
            let mut custom: Vec<String> = entries
                .flatten()
                .filter_map(|e| {
                    let p = e.path();
                    if p.extension().and_then(|s| s.to_str()) == Some("toml") {
                        p.file_stem().and_then(|s| s.to_str()).map(ToOwned::to_owned)
                    } else {
                        None
                    }
                })
                .collect();
            custom.sort();
            for name in custom {
                if !out.iter().any(|x| x.eq_ignore_ascii_case(&name)) {
                    out.push(name);
                }
            }
        }
        out
    }

    /// Serialize this theme to a clean user-editable TOML file.
    #[must_use]
    pub fn to_toml_string(&self) -> String {
        let h = format_hex_rgb;
        format!(
            "# smooth-panel custom theme\n\
             name = \"{}\"\n\
             base = \"smooth-dark\"\n\n\
             bar_bg = \"{}\"\n\
             bar_border = \"{}\"\n\
             surface = \"{}\"\n\
             surface_hover = \"{}\"\n\
             surface_active = \"{}\"\n\
             accent_start = \"{}\"\n\
             accent_end = \"{}\"\n\
             text_primary = \"{}\"\n\
             text_muted = \"{}\"\n\
             text_on_accent = \"{}\"\n\
             urgent = \"{}\"\n\
             ok = \"{}\"\n\
             warn = \"{}\"\n\
             danger = \"{}\"\n\
             popup_bg = \"{}\"\n\
             popup_border = \"{}\"\n\
             separator = \"{}\"\n",
            self.name,
            h(self.bar_bg),
            h(self.bar_border),
            h(self.surface),
            h(self.surface_hover),
            h(self.surface_active),
            h(self.accent_start),
            h(self.accent_end),
            h(self.text_primary),
            h(self.text_muted),
            h(self.text_on_accent),
            h(self.urgent),
            h(self.ok),
            h(self.warn),
            h(self.danger),
            h(self.popup_bg),
            h(self.popup_border),
            h(self.separator),
        )
    }

    /// True if the theme has a light background (used to tune glass specular highlights & shadows).
    #[must_use]
    pub fn is_light(&self) -> bool {
        let luma = 0.299 * f32::from(self.bar_bg[0])
            + 0.587 * f32::from(self.bar_bg[1])
            + 0.114 * f32::from(self.bar_bg[2]);
        luma > 140.0
    }

    #[must_use]
    pub fn smooth_dark() -> Self {
        Self {
            name: "smooth-dark".to_string(),
            bar_bg: [17, 21, 28, 255],
            bar_border: [39, 49, 64, 255],
            surface: [28, 35, 46, 255],
            surface_hover: [40, 50, 66, 255],
            surface_active: [31, 56, 70, 255],
            accent_start: [0, 194, 184, 255],   // Smooth Teal
            accent_end: [45, 136, 255, 255],    // Smooth Blue
            text_primary: [236, 242, 248, 255],
            text_muted: [148, 163, 184, 255],
            text_on_accent: [12, 18, 24, 255],
            urgent: [245, 158, 11, 255],
            ok: [34, 197, 94, 255],
            warn: [250, 204, 21, 255],
            danger: [239, 68, 68, 255],
            popup_bg: [21, 26, 35, 255],
            popup_border: [52, 66, 86, 255],
            separator: [46, 56, 72, 255],
        }
    }

    #[must_use]
    pub fn smooth_light() -> Self {
        Self {
            name: "smooth-light".to_string(),
            bar_bg: [243, 246, 250, 255],
            bar_border: [209, 218, 228, 255],
            surface: [228, 234, 242, 255],
            surface_hover: [214, 223, 235, 255],
            surface_active: [200, 233, 234, 255],
            accent_start: [0, 166, 166, 255],
            accent_end: [37, 99, 235, 255],
            text_primary: [20, 27, 38, 255],
            text_muted: [92, 107, 128, 255],
            text_on_accent: [255, 255, 255, 255],
            urgent: [217, 119, 6, 255],
            ok: [22, 163, 74, 255],
            warn: [202, 138, 4, 255],
            danger: [220, 38, 38, 255],
            popup_bg: [250, 251, 253, 255],
            popup_border: [194, 206, 220, 255],
            separator: [205, 215, 226, 255],
        }
    }

    #[must_use]
    pub fn nord() -> Self {
        Self {
            name: "nord".to_string(),
            bar_bg: [46, 52, 64, 255],
            bar_border: [67, 76, 94, 255],
            surface: [59, 66, 82, 255],
            surface_hover: [76, 86, 106, 255],
            surface_active: [64, 92, 108, 255],
            accent_start: [136, 192, 208, 255],
            accent_end: [129, 161, 193, 255],
            text_primary: [236, 239, 244, 255],
            text_muted: [165, 177, 198, 255],
            text_on_accent: [46, 52, 64, 255],
            urgent: [235, 203, 139, 255],
            ok: [163, 190, 140, 255],
            warn: [235, 203, 139, 255],
            danger: [191, 97, 106, 255],
            popup_bg: [46, 52, 64, 255],
            popup_border: [76, 86, 106, 255],
            separator: [67, 76, 94, 255],
        }
    }

    #[must_use]
    pub fn catppuccin() -> Self {
        Self {
            name: "catppuccin".to_string(),
            bar_bg: [24, 24, 37, 255],
            bar_border: [49, 50, 68, 255],
            surface: [30, 30, 46, 255],
            surface_hover: [49, 50, 68, 255],
            surface_active: [44, 62, 82, 255],
            accent_start: [148, 226, 213, 255],
            accent_end: [137, 180, 250, 255],
            text_primary: [205, 214, 244, 255],
            text_muted: [147, 153, 178, 255],
            text_on_accent: [17, 17, 27, 255],
            urgent: [249, 226, 175, 255],
            ok: [166, 227, 161, 255],
            warn: [249, 226, 175, 255],
            danger: [243, 139, 168, 255],
            popup_bg: [30, 30, 46, 255],
            popup_border: [69, 71, 90, 255],
            separator: [49, 50, 68, 255],
        }
    }

    #[must_use]
    pub fn debian_slate() -> Self {
        Self {
            name: "debian-slate".to_string(),
            bar_bg: [26, 28, 34, 255],
            bar_border: [58, 52, 62, 255],
            surface: [38, 40, 48, 255],
            surface_hover: [54, 56, 68, 255],
            surface_active: [78, 36, 52, 255],
            accent_start: [215, 10, 83, 255], // Debian swirl crimson
            accent_end: [168, 4, 65, 255],
            text_primary: [242, 242, 246, 255],
            text_muted: [160, 164, 176, 255],
            text_on_accent: [255, 255, 255, 255],
            urgent: [245, 158, 11, 255],
            ok: [52, 211, 153, 255],
            warn: [251, 191, 36, 255],
            danger: [248, 113, 113, 255],
            popup_bg: [30, 32, 39, 255],
            popup_border: [72, 62, 74, 255],
            separator: [56, 58, 68, 255],
        }
    }
}

/// Parse `#RRGGBB` or `#RRGGBBAA` hex color string into `[r, g, b, a]`.
#[must_use]
pub fn parse_hex_rgba(raw: &str) -> Option<[u8; 4]> {
    let s = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    match s.len() {
        6 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok()?;
            let g = u8::from_str_radix(&s[2..4], 16).ok()?;
            let b = u8::from_str_radix(&s[4..6], 16).ok()?;
            Some([r, g, b, 255])
        }
        8 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok()?;
            let g = u8::from_str_radix(&s[2..4], 16).ok()?;
            let b = u8::from_str_radix(&s[4..6], 16).ok()?;
            let a = u8::from_str_radix(&s[6..8], 16).ok()?;
            Some([r, g, b, a])
        }
        _ => None,
    }
}

fn format_hex_rgb(rgba: [u8; 4]) -> String {
    format!("#{:02x}{:02x}{:02x}", rgba[0], rgba[1], rgba[2])
}

#[must_use]
pub fn skia_color(rgba: [u8; 4]) -> Color {
    Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_custom_theme_and_applies_color_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let toml_src = "name = \"dracula\"\nbase = \"smooth-dark\"\naccent_start = \"#ff79c6\"\naccent_end = \"#bd93f9\"\n";
        std::fs::write(dir.path().join("dracula.toml"), toml_src).unwrap();

        let cfg = PanelConfig {
            theme: "dracula".into(),
            bar_bg_override: "#1e1f29".into(),
            ..PanelConfig::default()
        };

        let t = Theme::resolve(&cfg, dir.path());
        assert_eq!(t.name, "dracula");
        assert_eq!(t.accent_start, [0xff, 0x79, 0xc6, 0xff]);
        assert_eq!(t.accent_end, [0xbd, 0x93, 0xf9, 0xff]);
        assert_eq!(t.bar_bg, [0x1e, 0x1f, 0x29, 0xff]);

        let names = Theme::list_available(dir.path());
        assert!(names.contains(&"dracula".to_string()));
        assert!(names.contains(&"smooth-dark".to_string()));
    }
}
