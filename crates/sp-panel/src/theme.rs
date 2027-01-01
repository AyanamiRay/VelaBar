//! Color themes for `smooth-panel`, anchored by Smooth's teal->blue Presence identity.

use tiny_skia::Color;

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub name: &'static str,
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

    #[must_use]
    pub const fn smooth_dark() -> Self {
        Self {
            name: "smooth-dark",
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
    pub const fn smooth_light() -> Self {
        Self {
            name: "smooth-light",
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
    pub const fn nord() -> Self {
        Self {
            name: "nord",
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
    pub const fn catppuccin() -> Self {
        Self {
            name: "catppuccin",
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
    pub const fn debian_slate() -> Self {
        Self {
            name: "debian-slate",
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

#[must_use]
pub fn skia_color(rgba: [u8; 4]) -> Color {
    Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3])
}
