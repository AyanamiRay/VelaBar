//! Kora Presence Design Language: 14 flagship themes (10 dark + 4 light), Portal `auto`
//! dark/light mode, three-tier surface elevation, `oled_care` highlight softening,
//! WCAG AA contrast verification, and premultiplied `ARGB8888`.

use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    Auto,
}

pub const BUILTIN_THEMES: &[&str] = &[
    "kora-dark",
    "tokyo-night",
    "catppuccin",
    "nord",
    "debian-slate",
    "rose-pine",
    "gruvbox-dark",
    "kanagawa",
    "everforest",
    "dracula",
    "kora-light",
    "catppuccin-latte",
    "rose-pine-dawn",
    "solarized-light",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KoraTheme {
    pub name: String,
    pub surface_0: [u8; 4],
    pub surface_1: [u8; 4],
    pub surface_2: [u8; 4],
    pub surface_hover: [u8; 4],
    pub surface_active: [u8; 4],
    pub border: [u8; 4],
    pub specular_top: [u8; 4],
    pub accent_start: [u8; 4],
    pub accent_end: [u8; 4],
    pub text_primary: [u8; 4],
    pub text_muted: [u8; 4],
    pub text_on_accent: [u8; 4],
    pub ok: [u8; 4],
    pub warn: [u8; 4],
    pub danger: [u8; 4],
    pub popup_bg: [u8; 4],
    pub separator: [u8; 4],
}

impl KoraTheme {
    #[must_use]
    pub fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Light => Self::kora_light(),
            ThemeMode::Dark | ThemeMode::Auto => Self::kora_dark(),
        }
    }

    #[must_use]
    pub fn by_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "tokyo-night" | "tokyonight" => Self::tokyo_night(),
            "catppuccin" | "catppuccin-mocha" | "mocha" => Self::catppuccin(),
            "nord" => Self::nord(),
            "debian-slate" | "debian" => Self::debian_slate(),
            "rose-pine" | "rosepine" => Self::rose_pine(),
            "gruvbox" | "gruvbox-dark" => Self::gruvbox_dark(),
            "kanagawa" | "kanagawa-wave" => Self::kanagawa(),
            "everforest" | "everforest-dark" => Self::everforest(),
            "dracula" => Self::dracula(),
            "kora-light" | "light" => Self::kora_light(),
            "catppuccin-latte" | "latte" => Self::catppuccin_latte(),
            "rose-pine-dawn" | "dawn" => Self::rose_pine_dawn(),
            "solarized-light" | "solarized" => Self::solarized_light(),
            _ => Self::kora_dark(),
        }
    }

    #[must_use]
    pub fn resolve(
        name: &str,
        themes_dir: &Path,
        portal_prefers_light: bool,
        opacity_pct: u16,
        oled_care: bool,
    ) -> Self {
        let effective = if name.trim().eq_ignore_ascii_case("auto") {
            if portal_prefers_light {
                "kora-light"
            } else {
                "kora-dark"
            }
        } else {
            name.trim()
        };
        let mut t = Self::load_custom(themes_dir, effective)
            .unwrap_or_else(|| Self::by_name(effective));
        t.surface_1[3] = ((u32::from(opacity_pct.clamp(45, 100)) * 255 + 50) / 100) as u8;
        if oled_care && !t.is_light() {
            t.specular_top[3] = t.specular_top[3].min(10);
            for ch in &mut t.text_primary[0..3] {
                *ch = (*ch).min(228);
            }
        }
        t
    }

    #[must_use]
    pub fn load_custom(themes_dir: &Path, name: &str) -> Option<Self> {
        if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
            return None;
        }
        let raw = std::fs::read_to_string(themes_dir.join(format!("{name}.toml"))).ok()?;
        let table: toml::Table = toml::from_str(&raw).ok()?;
        let base = table
            .get("base")
            .and_then(toml::Value::as_str)
            .unwrap_or("kora-dark");
        let mut t = Self::by_name(base);
        t.name = name.to_string();
        let apply = |k: &str, slot: &mut [u8; 4]| {
            if let Some(hex) = table.get(k).and_then(toml::Value::as_str) {
                if let Some(rgba) = parse_hex_rgba(hex) {
                    *slot = rgba;
                }
            }
        };
        apply("surface_0", &mut t.surface_0);
        apply("surface_1", &mut t.surface_1);
        apply("surface_2", &mut t.surface_2);
        apply("accent_start", &mut t.accent_start);
        apply("accent_end", &mut t.accent_end);
        apply("text_primary", &mut t.text_primary);
        apply("text_muted", &mut t.text_muted);
        Some(t)
    }

    #[must_use]
    pub fn is_light(&self) -> bool {
        let luma = 299 * u32::from(self.surface_1[0])
            + 587 * u32::from(self.surface_1[1])
            + 114 * u32::from(self.surface_1[2]);
        luma > 140_000
    }

    #[must_use]
    pub fn kora_dark() -> Self {
        Self {
            name: "kora-dark".into(),
            surface_0: [12, 15, 21, 255],
            surface_1: [17, 22, 30, 232],
            surface_2: [28, 36, 48, 238],
            surface_hover: [40, 51, 68, 245],
            surface_active: [26, 58, 74, 248],
            border: [10, 13, 18, 128],
            specular_top: [255, 255, 255, 21],
            accent_start: [32, 201, 192, 255],
            accent_end: [56, 139, 253, 255],
            text_primary: [236, 242, 248, 255],
            text_muted: [148, 163, 184, 255],
            text_on_accent: [10, 16, 22, 255],
            ok: [34, 197, 94, 255],
            warn: [245, 158, 11, 255],
            danger: [239, 68, 68, 255],
            popup_bg: [19, 24, 33, 248],
            separator: [44, 55, 72, 255],
        }
    }

    #[must_use]
    pub fn tokyo_night() -> Self {
        Self {
            name: "tokyo-night".into(),
            surface_0: [22, 22, 30, 255],
            surface_1: [26, 27, 38, 232],
            surface_2: [36, 40, 59, 238],
            surface_hover: [52, 59, 88, 245],
            surface_active: [45, 63, 102, 248],
            border: [16, 16, 24, 135],
            specular_top: [255, 255, 255, 20],
            accent_start: [122, 162, 247, 255],
            accent_end: [187, 154, 247, 255],
            text_primary: [192, 202, 245, 255],
            text_muted: [120, 128, 166, 255],
            text_on_accent: [22, 22, 30, 255],
            ok: [158, 206, 106, 255],
            warn: [224, 175, 104, 255],
            danger: [247, 118, 142, 255],
            popup_bg: [26, 27, 38, 248],
            separator: [52, 59, 88, 255],
        }
    }

    #[must_use]
    pub fn catppuccin() -> Self {
        Self {
            name: "catppuccin".into(),
            surface_0: [17, 17, 27, 255],
            surface_1: [24, 24, 37, 232],
            surface_2: [30, 30, 46, 238],
            surface_hover: [49, 50, 68, 245],
            surface_active: [44, 62, 82, 248],
            border: [17, 17, 27, 135],
            specular_top: [255, 255, 255, 20],
            accent_start: [148, 226, 213, 255],
            accent_end: [137, 180, 250, 255],
            text_primary: [205, 214, 244, 255],
            text_muted: [147, 153, 178, 255],
            text_on_accent: [17, 17, 27, 255],
            ok: [166, 227, 161, 255],
            warn: [249, 226, 175, 255],
            danger: [243, 139, 168, 255],
            popup_bg: [30, 30, 46, 248],
            separator: [49, 50, 68, 255],
        }
    }

    #[must_use]
    pub fn nord() -> Self {
        Self {
            name: "nord".into(),
            surface_0: [36, 41, 51, 255],
            surface_1: [46, 52, 64, 232],
            surface_2: [59, 66, 82, 238],
            surface_hover: [76, 86, 106, 245],
            surface_active: [64, 92, 108, 248],
            border: [32, 37, 46, 128],
            specular_top: [255, 255, 255, 20],
            accent_start: [136, 192, 208, 255],
            accent_end: [129, 161, 193, 255],
            text_primary: [236, 239, 244, 255],
            text_muted: [165, 177, 198, 255],
            text_on_accent: [46, 52, 64, 255],
            ok: [163, 190, 140, 255],
            warn: [235, 203, 139, 255],
            danger: [191, 97, 106, 255],
            popup_bg: [46, 52, 64, 248],
            separator: [67, 76, 94, 255],
        }
    }

    #[must_use]
    pub fn debian_slate() -> Self {
        Self {
            name: "debian-slate".into(),
            surface_0: [19, 20, 25, 255],
            surface_1: [26, 28, 34, 232],
            surface_2: [38, 40, 48, 238],
            surface_hover: [54, 56, 68, 245],
            surface_active: [78, 36, 52, 248],
            border: [15, 16, 20, 135],
            specular_top: [255, 255, 255, 20],
            accent_start: [215, 10, 83, 255],
            accent_end: [168, 4, 65, 255],
            text_primary: [242, 242, 246, 255],
            text_muted: [160, 164, 176, 255],
            text_on_accent: [255, 255, 255, 255],
            ok: [52, 211, 153, 255],
            warn: [251, 191, 36, 255],
            danger: [248, 113, 113, 255],
            popup_bg: [30, 32, 39, 248],
            separator: [56, 58, 68, 255],
        }
    }

    #[must_use]
    pub fn rose_pine() -> Self {
        Self {
            name: "rose-pine".into(),
            surface_0: [25, 23, 36, 255],
            surface_1: [31, 29, 46, 234],
            surface_2: [38, 35, 58, 240],
            surface_hover: [64, 61, 82, 245],
            surface_active: [82, 79, 103, 248],
            border: [20, 18, 30, 140],
            specular_top: [255, 245, 240, 20],
            accent_start: [235, 188, 186, 255],
            accent_end: [196, 167, 231, 255],
            text_primary: [224, 222, 244, 255],
            text_muted: [144, 140, 170, 255],
            text_on_accent: [25, 23, 36, 255],
            ok: [156, 207, 216, 255],
            warn: [246, 193, 119, 255],
            danger: [235, 111, 146, 255],
            popup_bg: [31, 29, 46, 248],
            separator: [64, 61, 82, 255],
        }
    }

    #[must_use]
    pub fn gruvbox_dark() -> Self {
        Self {
            name: "gruvbox-dark".into(),
            surface_0: [29, 32, 33, 255],
            surface_1: [40, 40, 40, 236],
            surface_2: [60, 56, 54, 242],
            surface_hover: [80, 73, 69, 246],
            surface_active: [102, 92, 84, 248],
            border: [24, 24, 24, 150],
            specular_top: [251, 241, 199, 18],
            accent_start: [250, 189, 47, 255],
            accent_end: [142, 192, 124, 255],
            text_primary: [235, 219, 178, 255],
            text_muted: [168, 153, 132, 255],
            text_on_accent: [29, 32, 33, 255],
            ok: [184, 187, 38, 255],
            warn: [254, 128, 25, 255],
            danger: [251, 73, 52, 255],
            popup_bg: [40, 40, 40, 248],
            separator: [80, 73, 69, 255],
        }
    }

    #[must_use]
    pub fn kanagawa() -> Self {
        Self {
            name: "kanagawa".into(),
            surface_0: [22, 22, 29, 255],
            surface_1: [31, 31, 40, 234],
            surface_2: [42, 42, 55, 240],
            surface_hover: [54, 54, 70, 246],
            surface_active: [45, 79, 103, 248],
            border: [18, 18, 24, 145],
            specular_top: [220, 215, 186, 18],
            accent_start: [126, 156, 216, 255],
            accent_end: [149, 127, 184, 255],
            text_primary: [220, 215, 186, 255],
            text_muted: [147, 143, 125, 255],
            text_on_accent: [22, 22, 29, 255],
            ok: [152, 187, 108, 255],
            warn: [230, 195, 132, 255],
            danger: [255, 93, 98, 255],
            popup_bg: [31, 31, 40, 248],
            separator: [54, 54, 70, 255],
        }
    }

    #[must_use]
    pub fn everforest() -> Self {
        Self {
            name: "everforest".into(),
            surface_0: [35, 42, 46, 255],
            surface_1: [45, 53, 59, 235],
            surface_2: [52, 63, 68, 242],
            surface_hover: [61, 72, 77, 246],
            surface_active: [66, 80, 71, 248],
            border: [28, 34, 38, 145],
            specular_top: [211, 198, 170, 18],
            accent_start: [167, 192, 128, 255],
            accent_end: [131, 192, 146, 255],
            text_primary: [211, 198, 170, 255],
            text_muted: [133, 146, 137, 255],
            text_on_accent: [35, 42, 46, 255],
            ok: [167, 192, 128, 255],
            warn: [219, 188, 127, 255],
            danger: [230, 126, 128, 255],
            popup_bg: [45, 53, 59, 248],
            separator: [71, 82, 88, 255],
        }
    }

    #[must_use]
    pub fn dracula() -> Self {
        Self {
            name: "dracula".into(),
            surface_0: [33, 34, 44, 255],
            surface_1: [40, 42, 54, 234],
            surface_2: [52, 55, 70, 240],
            surface_hover: [68, 71, 90, 246],
            surface_active: [80, 70, 108, 248],
            border: [25, 26, 33, 145],
            specular_top: [248, 248, 242, 20],
            accent_start: [189, 147, 249, 255],
            accent_end: [139, 233, 253, 255],
            text_primary: [248, 248, 242, 255],
            text_muted: [152, 162, 198, 255],
            text_on_accent: [33, 34, 44, 255],
            ok: [80, 250, 123, 255],
            warn: [241, 250, 140, 255],
            danger: [255, 85, 85, 255],
            popup_bg: [40, 42, 54, 248],
            separator: [68, 71, 90, 255],
        }
    }

    #[must_use]
    pub fn kora_light() -> Self {
        Self {
            name: "kora-light".into(),
            surface_0: [236, 240, 246, 255],
            surface_1: [246, 248, 252, 238],
            surface_2: [231, 237, 245, 244],
            surface_hover: [216, 225, 237, 248],
            surface_active: [202, 234, 236, 250],
            border: [204, 214, 226, 210],
            specular_top: [255, 255, 255, 180],
            accent_start: [0, 130, 136, 255],
            accent_end: [37, 99, 235, 255],
            text_primary: [20, 27, 38, 255],
            text_muted: [88, 102, 122, 255],
            text_on_accent: [255, 255, 255, 255],
            ok: [22, 163, 74, 255],
            warn: [202, 138, 4, 255],
            danger: [220, 38, 38, 255],
            popup_bg: [250, 251, 253, 250],
            separator: [208, 217, 228, 255],
        }
    }

    #[must_use]
    pub fn catppuccin_latte() -> Self {
        Self {
            name: "catppuccin-latte".into(),
            surface_0: [230, 233, 239, 255],
            surface_1: [239, 241, 245, 240],
            surface_2: [220, 224, 232, 245],
            surface_hover: [204, 208, 218, 248],
            surface_active: [188, 212, 242, 250],
            border: [188, 192, 204, 210],
            specular_top: [255, 255, 255, 190],
            accent_start: [30, 102, 245, 255],
            accent_end: [114, 135, 253, 255],
            text_primary: [76, 79, 105, 255],
            text_muted: [108, 111, 133, 255],
            text_on_accent: [255, 255, 255, 255],
            ok: [64, 160, 43, 255],
            warn: [223, 142, 29, 255],
            danger: [210, 15, 57, 255],
            popup_bg: [239, 241, 245, 252],
            separator: [204, 208, 218, 255],
        }
    }

    #[must_use]
    pub fn rose_pine_dawn() -> Self {
        Self {
            name: "rose-pine-dawn".into(),
            surface_0: [242, 233, 225, 255],
            surface_1: [250, 244, 237, 240],
            surface_2: [244, 237, 232, 246],
            surface_hover: [235, 225, 218, 248],
            surface_active: [230, 210, 218, 250],
            border: [223, 218, 217, 215],
            specular_top: [255, 253, 250, 190],
            accent_start: [180, 99, 122, 255],
            accent_end: [144, 122, 169, 255],
            text_primary: [87, 82, 121, 255],
            text_muted: [121, 117, 147, 255],
            text_on_accent: [255, 255, 255, 255],
            ok: [40, 105, 131, 255],
            warn: [234, 157, 52, 255],
            danger: [180, 99, 122, 255],
            popup_bg: [255, 250, 243, 252],
            separator: [223, 218, 217, 255],
        }
    }

    #[must_use]
    pub fn solarized_light() -> Self {
        Self {
            name: "solarized-light".into(),
            surface_0: [238, 232, 213, 255],
            surface_1: [253, 246, 227, 242],
            surface_2: [238, 232, 213, 246],
            surface_hover: [224, 217, 196, 248],
            surface_active: [204, 226, 230, 250],
            border: [211, 203, 184, 215],
            specular_top: [255, 252, 244, 190],
            accent_start: [38, 139, 210, 255],
            accent_end: [42, 161, 152, 255],
            text_primary: [7, 54, 66, 255],
            text_muted: [101, 123, 131, 255],
            text_on_accent: [253, 246, 227, 255],
            ok: [133, 153, 0, 255],
            warn: [181, 137, 0, 255],
            danger: [220, 50, 47, 255],
            popup_bg: [253, 246, 227, 252],
            separator: [211, 203, 184, 255],
        }
    }
}

#[inline]
#[must_use]
pub const fn premul_argb8888(rgba: [u8; 4]) -> [u8; 4] {
    let a = rgba[3] as u16;
    let r = ((rgba[0] as u16 * a + 127) / 255) as u8;
    let g = ((rgba[1] as u16 * a + 127) / 255) as u8;
    let b = ((rgba[2] as u16 * a + 127) / 255) as u8;
    [b, g, r, rgba[3]]
}

#[must_use]
pub fn parse_hex_rgba(raw: &str) -> Option<[u8; 4]> {
    let s = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    match s.len() {
        6 => Some([
            u8::from_str_radix(&s[0..2], 16).ok()?,
            u8::from_str_radix(&s[2..4], 16).ok()?,
            u8::from_str_radix(&s[4..6], 16).ok()?,
            255,
        ]),
        8 => Some([
            u8::from_str_radix(&s[0..2], 16).ok()?,
            u8::from_str_radix(&s[2..4], 16).ok()?,
            u8::from_str_radix(&s[4..6], 16).ok()?,
            u8::from_str_radix(&s[6..8], 16).ok()?,
        ]),
        _ => None,
    }
}

#[must_use]
pub fn format_hex_rgb(rgba: [u8; 4]) -> String {
    format!("#{:02x}{:02x}{:02x}", rgba[0], rgba[1], rgba[2])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallpaper::wcag_contrast_ratio;

    #[test]
    fn all_14_builtin_themes_meet_wcag_aa_primary_text_contrast() {
        assert_eq!(BUILTIN_THEMES.len(), 14);
        for name in BUILTIN_THEMES {
            let t = KoraTheme::by_name(name);
            assert_eq!(t.name, *name);
            let ratio = wcag_contrast_ratio(
                [t.text_primary[0], t.text_primary[1], t.text_primary[2]],
                [t.surface_1[0], t.surface_1[1], t.surface_1[2]],
            );
            assert!(
                ratio >= 4.5,
                "theme '{name}' failed WCAG AA text_primary contrast: {ratio:.2}"
            );
        }
    }
}
