//! Typed settings registry and TOML store for `smooth-panel`.
//!
//! Directly modeled on `SmooAI/smooth`'s `th settings` architecture:
//! - Single human-readable TOML file (`~/.config/smooth-panel/settings.toml`)
//! - Explicit precedence: `Env > File > Default`
//! - Strong type & range validation on write
//! - Helpful fuzzy key suggestions on typos
//! - Machine-readable `--json` projections and rich `explain` metadata
//! - Live hot-reloadable flags vs restart-required flags

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::paths::AppPaths;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKind {
    Bool,
    U16 { min: u16, max: u16 },
    Enum(&'static [&'static str]),
    String,
    List,
}

impl fmt::Display for SettingKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool => write!(f, "bool (true|false)"),
            Self::U16 { min, max } => write!(f, "integer ({min}..={max})"),
            Self::Enum(opts) => write!(f, "enum ({})", opts.join("|")),
            Self::String => write!(f, "string"),
            Self::List => write!(f, "comma-separated list"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingDef {
    pub key: &'static str,
    pub env: &'static str,
    pub kind: SettingKind,
    pub default_raw: &'static str,
    pub description: &'static str,
    pub hot_reload: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TypedValue {
    Bool(bool),
    U16(u16),
    String(String),
    List(Vec<String>),
}

impl TypedValue {
    #[must_use]
    pub fn to_raw(&self) -> String {
        match self {
            Self::Bool(b) => b.to_string(),
            Self::U16(n) => n.to_string(),
            Self::String(s) => s.clone(),
            Self::List(items) => items.join(","),
        }
    }

    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Bool(b) => serde_json::Value::Bool(*b),
            Self::U16(n) => serde_json::Value::Number((*n).into()),
            Self::String(s) => serde_json::Value::String(s.clone()),
            Self::List(items) => serde_json::Value::Array(
                items.iter().map(|s| serde_json::Value::String(s.clone())).collect(),
            ),
        }
    }

    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_u16(&self) -> Option<u16> {
        match self {
            Self::U16(n) => Some(*n),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_list(&self) -> Option<&[String]> {
        match self {
            Self::List(v) => Some(v.as_slice()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Env,
    File,
    Default,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env => write!(f, "env"),
            Self::File => write!(f, "file"),
            Self::Default => write!(f, "default"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Resolved {
    pub def: &'static SettingDef,
    pub value: TypedValue,
    pub source: Source,
}

impl Resolved {
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "key": self.def.key,
            "value": self.value.to_json(),
            "source": self.source,
            "default": self.def.default_raw,
            "env": self.def.env,
            "type": self.def.kind.to_string(),
            "hot_reload": self.def.hot_reload,
            "description": self.def.description,
        })
    }
}

const POSITIONS: &[&str] = &["top", "bottom"];
pub const BUILTIN_THEMES: &[&str] = &[
    "smooth-dark",
    "smooth-light",
    "nord",
    "catppuccin",
    "debian-slate",
];
const AUTOHIDE_MODES: &[&str] = &["never", "always", "intellihide"];
const INDICATOR_STYLES: &[&str] = &["underline", "pill", "dot"];

/// Master settings registry — the single source of truth for CLI, panel, and docs.
pub const REGISTRY: &[SettingDef] = &[
    SettingDef {
        key: "panel.position",
        env: "SMOOTH_PANEL_POSITION",
        kind: SettingKind::Enum(POSITIONS),
        default_raw: "bottom",
        description: "Screen edge where the taskbar docks (`top` or `bottom`).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.height",
        env: "SMOOTH_PANEL_HEIGHT",
        kind: SettingKind::U16 { min: 24, max: 64 },
        default_raw: "36",
        description: "Taskbar height in pixels (24..=64).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.theme",
        env: "SMOOTH_PANEL_THEME",
        kind: SettingKind::String,
        default_raw: "smooth-dark",
        description: "Color theme (`smooth-dark`, `smooth-light`, `nord`, `catppuccin`, `debian-slate`, or custom file in `~/.config/smooth-panel/themes/<name>.toml`).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.font_family",
        env: "SMOOTH_PANEL_FONT_FAMILY",
        kind: SettingKind::String,
        default_raw: "",
        description: "Custom UI font family name (empty = fast selective system Sans + CJK fallback).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.radius",
        env: "SMOOTH_PANEL_RADIUS",
        kind: SettingKind::U16 { min: 0, max: 20 },
        default_raw: "7",
        description: "Corner radius in logical pixels for pills and floating dock (0..=20).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.indicator_style",
        env: "SMOOTH_PANEL_INDICATOR_STYLE",
        kind: SettingKind::Enum(INDICATOR_STYLES),
        default_raw: "underline",
        description: "Active window indicator style (`underline`, `pill`, or `dot`).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.scale",
        env: "SMOOTH_PANEL_SCALE",
        kind: SettingKind::String,
        default_raw: "auto",
        description: "HiDPI UI scale factor (`auto` reads X11 `Xft.dpi`, or explicit float like `1.0`, `1.25`, `1.5`, `2.0`).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.autohide",
        env: "SMOOTH_PANEL_AUTOHIDE",
        kind: SettingKind::Enum(AUTOHIDE_MODES),
        default_raw: "never",
        description: "Auto-hide mode (`never`, `always`, or `intellihide` which hides only when a window overlaps the bar).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.modules_left",
        env: "SMOOTH_PANEL_MODULES_LEFT",
        kind: SettingKind::List,
        default_raw: "launcher,pinned,workspaces",
        description: "Ordered list of modules on the left side (`launcher`, `pinned`, `workspaces`, `custom`, …).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.modules_center",
        env: "SMOOTH_PANEL_MODULES_CENTER",
        kind: SettingKind::List,
        default_raw: "windows",
        description: "Ordered list of modules in the center (`windows`, `clock`, `workspaces`, `custom`, …).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.modules_right",
        env: "SMOOTH_PANEL_MODULES_RIGHT",
        kind: SettingKind::List,
        default_raw: "tray,custom,sysmon,network,volume,battery,clock,power",
        description: "Ordered list of modules on the right side (`tray`, `custom`, `sysmon`, `network`, `volume`, `battery`, `clock`, `power`).",
        hot_reload: true,
    },
    SettingDef {
        key: "theme.accent_start",
        env: "SMOOTH_PANEL_ACCENT_START",
        kind: SettingKind::String,
        default_raw: "",
        description: "Optional hex color override for theme gradient accent start (e.g. `#ff79c6`).",
        hot_reload: true,
    },
    SettingDef {
        key: "theme.accent_end",
        env: "SMOOTH_PANEL_ACCENT_END",
        kind: SettingKind::String,
        default_raw: "",
        description: "Optional hex color override for theme gradient accent end (e.g. `#bd93f9`).",
        hot_reload: true,
    },
    SettingDef {
        key: "theme.bar_bg",
        env: "SMOOTH_PANEL_BAR_BG",
        kind: SettingKind::String,
        default_raw: "",
        description: "Optional hex color override for the taskbar background (e.g. `#11151c`).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.monitor",
        env: "SMOOTH_PANEL_MONITOR",
        kind: SettingKind::String,
        default_raw: "primary",
        description: "Target monitor (`primary`, `all` for every monitor, name like `HDMI-1`, or index `0`).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.monitor_windows_only",
        env: "SMOOTH_PANEL_MONITOR_WINDOWS_ONLY",
        kind: SettingKind::Bool,
        default_raw: "false",
        description: "When multiple monitors have panels (`panel.monitor=all`), show each monitor's own windows only.",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.opacity",
        env: "SMOOTH_PANEL_OPACITY",
        kind: SettingKind::U16 { min: 50, max: 100 },
        default_raw: "96",
        description: "Panel background opacity percentage (50..=100; active when an X11 compositor is running).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.floating",
        env: "SMOOTH_PANEL_FLOATING",
        kind: SettingKind::Bool,
        default_raw: "false",
        description: "Render as a floating rounded dock pill with subtle edge margins.",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.animations",
        env: "SMOOTH_PANEL_ANIMATIONS",
        kind: SettingKind::Bool,
        default_raw: "true",
        description: "Enable 60fps ease-out animations for hover fades, popup slide-in, tooltips, and scrolling.",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.show_tooltips",
        env: "SMOOTH_PANEL_TOOLTIPS",
        kind: SettingKind::Bool,
        default_raw: "true",
        description: "Show smooth hover preview tooltips for windows, pinned apps, and system indicators.",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.font_size",
        env: "SMOOTH_PANEL_FONT_SIZE",
        kind: SettingKind::U16 { min: 10, max: 24 },
        default_raw: "13",
        description: "Base UI font size in pixels (10..=24).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.max_window_width",
        env: "SMOOTH_PANEL_MAX_WINDOW_WIDTH",
        kind: SettingKind::U16 { min: 100, max: 360 },
        default_raw: "210",
        description: "Maximum width in pixels for each open-window button on the taskbar.",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.taskbar_all_workspaces",
        env: "SMOOTH_PANEL_ALL_WORKSPACES",
        kind: SettingKind::Bool,
        default_raw: "false",
        description: "Show windows from all virtual desktops instead of only the active desktop.",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.show_window_icons",
        env: "SMOOTH_PANEL_SHOW_WINDOW_ICONS",
        kind: SettingKind::Bool,
        default_raw: "true",
        description: "Render X11 `_NET_WM_ICON` application icons inside taskbar window buttons.",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.show_workspaces",
        env: "SMOOTH_PANEL_SHOW_WORKSPACES",
        kind: SettingKind::Bool,
        default_raw: "true",
        description: "Display the virtual desktop / workspace switcher on the left.",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.show_tray",
        env: "SMOOTH_PANEL_SHOW_TRAY",
        kind: SettingKind::Bool,
        default_raw: "true",
        description: "Enable the XEmbed system tray (`_NET_SYSTEM_TRAY_S0`) for third-party tray apps.",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.show_sysmon",
        env: "SMOOTH_PANEL_SHOW_SYSMON",
        kind: SettingKind::Bool,
        default_raw: "true",
        description: "Show compact live CPU and RAM usage meters.",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.show_volume",
        env: "SMOOTH_PANEL_SHOW_VOLUME",
        kind: SettingKind::Bool,
        default_raw: "true",
        description: "Show audio volume indicator (scroll wheel adjusts volume, click toggles mute).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.show_network",
        env: "SMOOTH_PANEL_SHOW_NETWORK",
        kind: SettingKind::Bool,
        default_raw: "true",
        description: "Show active network link (Wi-Fi / Ethernet) status.",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.show_battery",
        env: "SMOOTH_PANEL_SHOW_BATTERY",
        kind: SettingKind::Bool,
        default_raw: "true",
        description: "Show battery percentage when a battery exists (auto-hidden on desktops).",
        hot_reload: true,
    },
    SettingDef {
        key: "panel.show_power",
        env: "SMOOTH_PANEL_SHOW_POWER",
        kind: SettingKind::Bool,
        default_raw: "true",
        description: "Show the session / power quick-action menu button at the far right.",
        hot_reload: true,
    },
    SettingDef {
        key: "clock.format",
        env: "SMOOTH_PANEL_CLOCK_FORMAT",
        kind: SettingKind::String,
        default_raw: "%m-%d %a %H:%M",
        description: "Chrono `strftime` format string for the taskbar clock.",
        hot_reload: true,
    },
    SettingDef {
        key: "clock.show_seconds",
        env: "SMOOTH_PANEL_CLOCK_SECONDS",
        kind: SettingKind::Bool,
        default_raw: "false",
        description: "Include seconds in the clock (forces `%H:%M:%S` when default format is used).",
        hot_reload: true,
    },
    SettingDef {
        key: "pinned.apps",
        env: "SMOOTH_PANEL_PINNED_APPS",
        kind: SettingKind::List,
        default_raw: "firefox-esr,org.gnome.Terminal,org.gnome.Nautilus",
        description: "Comma-separated `.desktop` IDs or executable names pinned as quick-launch shortcuts.",
        hot_reload: true,
    },
    SettingDef {
        key: "supervisor.max_attempts",
        env: "SMOOTH_PANEL_MAX_ATTEMPTS",
        kind: SettingKind::U16 { min: 1, max: 50 },
        default_raw: "8",
        description: "Maximum consecutive crash respawns before the supervisor gives up.",
        hot_reload: false,
    },
    SettingDef {
        key: "supervisor.health_interval_secs",
        env: "SMOOTH_PANEL_HEALTH_INTERVAL",
        kind: SettingKind::U16 { min: 5, max: 300 },
        default_raw: "15",
        description: "Seconds between supervisor IPC health probes to detect hung UI.",
        hot_reload: false,
    },
    SettingDef {
        key: "autostart.wait_display_secs",
        env: "SMOOTH_PANEL_WAIT_DISPLAY",
        kind: SettingKind::U16 { min: 5, max: 120 },
        default_raw: "30",
        description: "Seconds to wait for the X11 display server to become ready at login.",
        hot_reload: false,
    },
];

/// Look up a setting definition by exact key.
#[must_use]
pub fn find_def(key: &str) -> Option<&'static SettingDef> {
    REGISTRY.iter().find(|d| d.key == key)
}

/// Look up a setting definition or return a helpful error with a closest-key suggestion.
pub fn require_def(key: &str) -> Result<&'static SettingDef> {
    if let Some(def) = find_def(key) {
        return Ok(def);
    }
    if let Some(suggestion) = suggest_key(key) {
        bail!("unknown setting `{key}` — did you mean `{suggestion}`?\nRun `sp settings list` to see all settings.");
    }
    bail!("unknown setting `{key}` — run `sp settings list` to see all settings.");
}

/// Parse and validate a raw CLI/env value against a `SettingDef`.
pub fn parse_value(def: &SettingDef, raw: &str) -> Result<TypedValue> {
    let trimmed = raw.trim();
    match def.kind {
        SettingKind::Bool => match trimmed.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(TypedValue::Bool(true)),
            "false" | "0" | "no" | "off" => Ok(TypedValue::Bool(false)),
            _ => bail!("invalid bool for `{}`: `{raw}` (expected true/false, yes/no, 1/0, on/off)", def.key),
        },
        SettingKind::U16 { min, max } => {
            let n: u16 = trimmed
                .parse()
                .with_context(|| format!("invalid integer for `{}`: `{raw}` (expected {min}..={max})", def.key))?;
            if n < min || n > max {
                bail!("value for `{}` out of range: {n} (allowed {min}..={max})", def.key);
            }
            Ok(TypedValue::U16(n))
        }
        SettingKind::Enum(opts) => {
            let lower = trimmed.to_ascii_lowercase();
            if let Some(&matched) = opts.iter().find(|&&o| o == lower) {
                Ok(TypedValue::String(matched.to_string()))
            } else {
                bail!(
                    "invalid value for `{}`: `{raw}` (allowed: {})",
                    def.key,
                    opts.join(", ")
                );
            }
        }
        SettingKind::String => Ok(TypedValue::String(trimmed.to_string())),
        SettingKind::List => {
            let items: Vec<String> = trimmed
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            Ok(TypedValue::List(items))
        }
    }
}

/// On-disk TOML settings file (`[section]\nkey = value`).
#[derive(Debug, Clone)]
pub struct SettingsFile {
    path: PathBuf,
    entries: BTreeMap<String, TypedValue>,
    pub parse_error: Option<String>,
}

impl SettingsFile {
    pub fn load_default() -> Result<Self> {
        let paths = AppPaths::discover()?;
        Ok(Self::load_from(paths.settings_file()))
    }

    pub fn load_from(path: PathBuf) -> Self {
        if !path.is_file() {
            return Self {
                path,
                entries: BTreeMap::new(),
                parse_error: None,
            };
        }
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                return Self {
                    path,
                    entries: BTreeMap::new(),
                    parse_error: Some(format!("read error: {e}")),
                };
            }
        };
        let table: toml::Table = match toml::from_str(&raw) {
            Ok(t) => t,
            Err(e) => {
                return Self {
                    path,
                    entries: BTreeMap::new(),
                    parse_error: Some(format!("invalid TOML: {e}")),
                };
            }
        };

        let mut entries = BTreeMap::new();
        for def in REGISTRY {
            if let Some(val) = lookup_toml_key(&table, def.key) {
                if let Ok(typed) = toml_to_typed(def, val) {
                    entries.insert(def.key.to_string(), typed);
                }
            }
        }
        Self {
            path,
            entries,
            parse_error: None,
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn set(&mut self, def: &SettingDef, val: TypedValue) {
        self.entries.insert(def.key.to_string(), val);
    }

    pub fn unset(&mut self, def: &SettingDef) -> bool {
        self.entries.remove(def.key).is_some()
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&TypedValue> {
        self.entries.get(key)
    }

    /// Persist to disk atomically (write temp file in same dir, then rename).
    pub fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let mut root = toml::Table::new();
        for (dotted, val) in &self.entries {
            let mut parts = dotted.splitn(2, '.');
            let section = parts.next().unwrap_or("panel");
            let leaf = parts.next().unwrap_or(dotted);
            let tbl = root
                .entry(section.to_string())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            if let toml::Value::Table(sec_tbl) = tbl {
                sec_tbl.insert(leaf.to_string(), typed_to_toml(val));
            }
        }
        let header = "# smooth-panel machine settings — edit directly or via `sp settings set <key> <value>`\n\n";
        let body = toml::to_string_pretty(&root).context("serializing settings TOML")?;
        let tmp = self.path.with_extension("toml.tmp");
        std::fs::write(&tmp, format!("{header}{body}"))
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("replacing {}", self.path.display()))?;
        Ok(())
    }
}

fn lookup_toml_key<'a>(table: &'a toml::Table, dotted: &str) -> Option<&'a toml::Value> {
    let (sec, leaf) = dotted.split_once('.')?;
    table.get(sec)?.as_table()?.get(leaf)
}

fn toml_to_typed(def: &SettingDef, val: &toml::Value) -> Result<TypedValue> {
    match (def.kind, val) {
        (SettingKind::Bool, toml::Value::Boolean(b)) => Ok(TypedValue::Bool(*b)),
        (SettingKind::U16 { min, max }, toml::Value::Integer(n)) => {
            let u = u16::try_from(*n).context("out of u16 range")?;
            if u < min || u > max {
                bail!("out of range");
            }
            Ok(TypedValue::U16(u))
        }
        (SettingKind::Enum(_), toml::Value::String(s)) => parse_value(def, s),
        (SettingKind::String, toml::Value::String(s)) => Ok(TypedValue::String(s.clone())),
        (SettingKind::List, toml::Value::Array(arr)) => {
            let items = arr
                .iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect();
            Ok(TypedValue::List(items))
        }
        (_, toml::Value::String(s)) => parse_value(def, s),
        _ => bail!("type mismatch for {}", def.key),
    }
}

fn typed_to_toml(val: &TypedValue) -> toml::Value {
    match val {
        TypedValue::Bool(b) => toml::Value::Boolean(*b),
        TypedValue::U16(n) => toml::Value::Integer(i64::from(*n)),
        TypedValue::String(s) => toml::Value::String(s.clone()),
        TypedValue::List(items) => {
            toml::Value::Array(items.iter().cloned().map(toml::Value::String).collect())
        }
    }
}

/// Resolves effective settings with `Env > File > Default` precedence.
#[derive(Debug, Clone)]
pub struct Resolver {
    pub file: SettingsFile,
    env: BTreeMap<String, String>,
}

impl Resolver {
    pub fn from_process() -> Result<Self> {
        let file = SettingsFile::load_default()?;
        let mut env = BTreeMap::new();
        for def in REGISTRY {
            if let Ok(v) = std::env::var(def.env) {
                if !v.trim().is_empty() {
                    env.insert(def.env.to_string(), v);
                }
            }
        }
        Ok(Self { file, env })
    }

    pub fn from_file_and_env(file: SettingsFile, env: BTreeMap<String, String>) -> Self {
        Self { file, env }
    }

    pub fn resolve(&self, key: &str) -> Result<Resolved> {
        let def = require_def(key)?;
        if let Some(raw) = self.env.get(def.env) {
            if let Ok(value) = parse_value(def, raw) {
                return Ok(Resolved {
                    def,
                    value,
                    source: Source::Env,
                });
            }
        }
        if let Some(value) = self.file.get(def.key) {
            return Ok(Resolved {
                def,
                value: value.clone(),
                source: Source::File,
            });
        }
        let value = parse_value(def, def.default_raw)
            .expect("built-in registry default must always parse");
        Ok(Resolved {
            def,
            value,
            source: Source::Default,
        })
    }

    #[must_use]
    pub fn resolve_all(&self) -> Vec<Resolved> {
        REGISTRY
            .iter()
            .map(|d| self.resolve(d.key).expect("registry key exists"))
            .collect()
    }

    #[must_use]
    pub fn to_panel_config(&self) -> PanelConfig {
        let get_str = |k: &str| {
            self.resolve(k)
                .ok()
                .and_then(|r| r.value.as_str().map(ToOwned::to_owned))
                .unwrap_or_default()
        };
        let get_u16 = |k: &str, fb: u16| {
            self.resolve(k)
                .ok()
                .and_then(|r| r.value.as_u16())
                .unwrap_or(fb)
        };
        let get_bool = |k: &str, fb: bool| {
            self.resolve(k)
                .ok()
                .and_then(|r| r.value.as_bool())
                .unwrap_or(fb)
        };
        let get_list = |k: &str| {
            self.resolve(k)
                .ok()
                .and_then(|r| r.value.as_list().map(|s| s.to_vec()))
                .unwrap_or_default()
        };

        let position = match get_str("panel.position").as_str() {
            "top" => PanelPosition::Top,
            _ => PanelPosition::Bottom,
        };
        let autohide = match get_str("panel.autohide").as_str() {
            "always" => AutoHideMode::Always,
            "intellihide" => AutoHideMode::IntelliHide,
            _ => AutoHideMode::Never,
        };
        let indicator_style = match get_str("panel.indicator_style").as_str() {
            "pill" => IndicatorStyle::Pill,
            "dot" => IndicatorStyle::Dot,
            _ => IndicatorStyle::Underline,
        };

        let show_seconds = get_bool("clock.show_seconds", false);
        let mut clock_format = get_str("clock.format");
        if show_seconds && clock_format == "%m-%d %a %H:%M" {
            clock_format = "%m-%d %a %H:%M:%S".to_string();
        }
        let clock_has_seconds = show_seconds || clock_format.contains("%S") || clock_format.contains("%T") || clock_format.contains("%X");

        PanelConfig {
            position,
            height: get_u16("panel.height", 36),
            theme: get_str("panel.theme"),
            font_family: get_str("panel.font_family"),
            radius: get_u16("panel.radius", 7),
            indicator_style,
            scale: get_str("panel.scale"),
            autohide,
            modules_left: get_list("panel.modules_left"),
            modules_center: get_list("panel.modules_center"),
            modules_right: get_list("panel.modules_right"),
            accent_start_override: get_str("theme.accent_start"),
            accent_end_override: get_str("theme.accent_end"),
            bar_bg_override: get_str("theme.bar_bg"),
            monitor: get_str("panel.monitor"),
            monitor_windows_only: get_bool("panel.monitor_windows_only", false),
            opacity: get_u16("panel.opacity", 96),
            floating: get_bool("panel.floating", false),
            animations: get_bool("panel.animations", true),
            show_tooltips: get_bool("panel.show_tooltips", true),
            font_size: get_u16("panel.font_size", 13),
            max_window_width: get_u16("panel.max_window_width", 210),
            taskbar_all_workspaces: get_bool("panel.taskbar_all_workspaces", false),
            show_window_icons: get_bool("panel.show_window_icons", true),
            show_workspaces: get_bool("panel.show_workspaces", true),
            show_tray: get_bool("panel.show_tray", true),
            show_sysmon: get_bool("panel.show_sysmon", true),
            show_volume: get_bool("panel.show_volume", true),
            show_network: get_bool("panel.show_network", true),
            show_battery: get_bool("panel.show_battery", true),
            show_power: get_bool("panel.show_power", true),
            clock_format,
            clock_show_seconds: clock_has_seconds,
            pinned_apps: get_list("pinned.apps"),
            supervisor_max_attempts: get_u16("supervisor.max_attempts", 8),
            supervisor_health_interval_secs: get_u16("supervisor.health_interval_secs", 15),
            wait_display_secs: get_u16("autostart.wait_display_secs", 30),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelPosition {
    Top,
    Bottom,
}

impl fmt::Display for PanelPosition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Top => write!(f, "top"),
            Self::Bottom => write!(f, "bottom"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoHideMode {
    Never,
    Always,
    IntelliHide,
}

impl fmt::Display for AutoHideMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Never => write!(f, "never"),
            Self::Always => write!(f, "always"),
            Self::IntelliHide => write!(f, "intellihide"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndicatorStyle {
    Underline,
    Pill,
    Dot,
}

impl fmt::Display for IndicatorStyle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Underline => write!(f, "underline"),
            Self::Pill => write!(f, "pill"),
            Self::Dot => write!(f, "dot"),
        }
    }
}

/// Strongly-typed materialized configuration consumed by `sp-panel` and the supervisor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelConfig {
    pub position: PanelPosition,
    pub height: u16,
    pub theme: String,
    pub font_family: String,
    pub radius: u16,
    pub indicator_style: IndicatorStyle,
    pub scale: String,
    pub autohide: AutoHideMode,
    pub modules_left: Vec<String>,
    pub modules_center: Vec<String>,
    pub modules_right: Vec<String>,
    pub accent_start_override: String,
    pub accent_end_override: String,
    pub bar_bg_override: String,
    pub monitor: String,
    pub monitor_windows_only: bool,
    pub opacity: u16,
    pub floating: bool,
    pub animations: bool,
    pub show_tooltips: bool,
    pub font_size: u16,
    pub max_window_width: u16,
    pub taskbar_all_workspaces: bool,
    pub show_window_icons: bool,
    pub show_workspaces: bool,
    pub show_tray: bool,
    pub show_sysmon: bool,
    pub show_volume: bool,
    pub show_network: bool,
    pub show_battery: bool,
    pub show_power: bool,
    pub clock_format: String,
    pub clock_show_seconds: bool,
    pub pinned_apps: Vec<String>,
    pub supervisor_max_attempts: u16,
    pub supervisor_health_interval_secs: u16,
    pub wait_display_secs: u16,
}

impl PanelConfig {
    /// Parse explicit `panel.scale` override (returns `None` for `"auto"` or invalid values).
    #[must_use]
    pub fn explicit_scale(&self) -> Option<f32> {
        let s = self.scale.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("auto") {
            return None;
        }
        s.parse::<f32>().ok().map(|v| v.clamp(0.75, 3.0))
    }
}

impl Default for PanelConfig {
    fn default() -> Self {
        let dummy = SettingsFile {
            path: PathBuf::new(),
            entries: BTreeMap::new(),
            parse_error: None,
        };
        Resolver::from_file_and_env(dummy, BTreeMap::new()).to_panel_config()
    }
}

fn suggest_key(input: &str) -> Option<&'static str> {
    let input_lower = input.to_ascii_lowercase();
    REGISTRY
        .iter()
        .map(|d| (d.key, edit_distance(&input_lower, d.key)))
        .filter(|(_, dist)| *dist <= 5)
        .min_by_key(|(_, dist)| *dist)
        .map(|(k, _)| k)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_registry_defaults_parse_cleanly() {
        for def in REGISTRY {
            parse_value(def, def.default_raw)
                .unwrap_or_else(|e| panic!("default for {} failed: {e}", def.key));
        }
    }

    #[test]
    fn env_beats_file_beats_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let mut file = SettingsFile::load_from(path.clone());
        let def = require_def("panel.height").unwrap();
        file.set(def, TypedValue::U16(44));
        file.save().unwrap();

        let reloaded = SettingsFile::load_from(path);
        let r1 = Resolver::from_file_and_env(reloaded.clone(), BTreeMap::new());
        let res = r1.resolve("panel.height").unwrap();
        assert_eq!(res.source, Source::File);
        assert_eq!(res.value, TypedValue::U16(44));

        let mut env = BTreeMap::new();
        env.insert("SMOOTH_PANEL_HEIGHT".to_string(), "52".to_string());
        let r2 = Resolver::from_file_and_env(reloaded, env);
        let res = r2.resolve("panel.height").unwrap();
        assert_eq!(res.source, Source::Env);
        assert_eq!(res.value, TypedValue::U16(52));
    }

    #[test]
    fn unknown_key_suggests_closest_match() {
        let err = require_def("panel.positon").unwrap_err().to_string();
        assert!(err.contains("panel.position"), "{err}");
    }

    #[test]
    fn range_and_enum_validation_reject_bad_values() {
        let h = require_def("panel.height").unwrap();
        assert!(parse_value(h, "10").is_err());
        assert!(parse_value(h, "99").is_err());
        assert!(parse_value(h, "36").is_ok());

        let p = require_def("panel.position").unwrap();
        assert!(parse_value(p, "left").is_err());
        assert_eq!(parse_value(p, "TOP").unwrap(), TypedValue::String("top".into()));
    }
}
