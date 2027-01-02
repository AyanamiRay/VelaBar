//! Unified theme tokens, zero-allocation EN/ZH i18n, XDG paths, OKLCH wallpaper color
//! extraction, non-destructive GTK4/Qt accent bridge, Chinese Pinyin, and Lunar calendar.

#![forbid(unsafe_code)]

pub mod bridge;
pub mod i18n;
pub mod lunar;
pub mod palette;
pub mod paths;
pub mod pinyin;
pub mod wallpaper;
