//! Typed `bar.toml` and `widgets.toml` configuration for `KoraBar`.

use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use kora_theme::i18n::Lang;
use kora_theme::palette::ThemeMode;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BarStyle {
    Bar,
    Floating,
    #[default]
    Islands,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BarEdge {
    #[default]
    Top,
    Bottom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BarConfig {
    pub style: BarStyle,
    pub edge: BarEdge,
    pub height_px: u32,
    pub max_width_px: u32,
    pub notch_safe_area_px: u32,
    pub theme: ThemeMode,
    pub theme_name: String,
    pub lang: Lang,
    pub font_family: String,
    pub show_lunar: bool,
    pub show_pomodoro: bool,
    pub show_caffeine: bool,
    pub show_ssh_capsule: bool,
    pub show_ai_button: bool,
    pub wallpaper_accent_sync: bool,
    pub pinned_apps: Vec<String>,
}

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            style: BarStyle::Islands,
            edge: BarEdge::Top,
            height_px: 38,
            max_width_px: 2240,
            notch_safe_area_px: 0,
            theme: ThemeMode::Dark,
            theme_name: "kora-dark".into(),
            lang: Lang::En,
            font_family: "Inter".into(),
            show_lunar: true,
            show_pomodoro: true,
            show_caffeine: true,
            show_ssh_capsule: true,
            show_ai_button: true,
            wallpaper_accent_sync: true,
            pinned_apps: vec![
                "kora-shell".into(),
                "firefox".into(),
                "org.kde.dolphin".into(),
            ],
        }
    }
}

impl BarConfig {
    pub fn load_or_default(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        toml::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let raw = toml::to_string_pretty(self)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, raw)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomWidgetDef {
    pub id: String,
    pub label: String,
    pub command: String,
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
    #[serde(default)]
    pub on_click: Option<String>,
}

fn default_interval_secs() -> u64 {
    10
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WidgetsFile {
    #[serde(default)]
    pub widgets: Vec<CustomWidgetDef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WidgetOutput {
    pub id: String,
    pub text: String,
    pub timed_out: bool,
}

impl WidgetsFile {
    pub fn load_or_default(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        toml::from_str(&raw).unwrap_or_default()
    }

    /// Execute a widget command inside `kora-sys`'s 5-second PGID timeout reaper sandbox.
    #[must_use]
    pub fn evaluate_widget(def: &CustomWidgetDef) -> WidgetOutput {
        match kora_sys::run_sandboxed_shell(&def.command, Duration::from_secs(5), 48) {
            Some(text) => WidgetOutput {
                id: def.id.clone(),
                text,
                timed_out: false,
            },
            None => WidgetOutput {
                id: def.id.clone(),
                text: String::new(),
                timed_out: true,
            },
        }
    }
}
