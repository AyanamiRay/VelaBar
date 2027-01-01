//! XDG `.desktop` application indexer, localized name parser, icon resolver, and launcher.
//!
//! Reads standard Debian desktop directories (`/usr/share/applications`,
//! `/usr/local/share/applications`, `~/.local/share/applications`, Flatpak exports),
//! supports `Name[zh_CN]` / locale fallback, strips freedesktop `%f`/`%u` field codes,
//! and launches applications detached from the panel process.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// A parsed XDG desktop application entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopApp {
    /// Desktop ID without `.desktop` suffix (e.g. `firefox-esr`, `org.gnome.Terminal`).
    pub id: String,
    pub name: String,
    pub generic_name: Option<String>,
    pub comment: Option<String>,
    pub exec: String,
    pub icon: Option<String>,
    pub categories: Vec<String>,
    pub terminal: bool,
    pub desktop_file: PathBuf,
}

impl DesktopApp {
    /// Primary user-facing category bucket for the launcher UI.
    #[must_use]
    pub fn primary_category(&self) -> &'static str {
        for cat in &self.categories {
            match cat.as_str() {
                "Development" | "IDE" => return "Development",
                "Network" | "WebBrowser" | "Email" | "InstantMessaging" => return "Internet",
                "System" | "TerminalEmulator" | "Monitor" | "FileManager" => return "System",
                "Office" | "TextEditor" => return "Office",
                "AudioVideo" | "Audio" | "Video" | "Graphics" => return "Media",
                "Settings" | "DesktopSettings" => return "Settings",
                "Utility" | "Accessories" => return "Utilities",
                "Game" => return "Games",
                _ => {}
            }
        }
        "Other"
    }

    /// Launch this desktop application detached (ignoring inherited stdio).
    pub fn launch(&self) -> Result<()> {
        let argv = parse_exec_line(&self.exec);
        let Some((program, args)) = argv.split_first() else {
            anyhow::bail!("empty Exec line in {}", self.desktop_file.display());
        };

        if self.terminal {
            let term = detect_terminal();
            let mut cmd = Command::new(&term);
            cmd.arg("-e").arg(program).args(args);
            spawn_detached(&mut cmd).with_context(|| format!("launching {} in {term}", self.name))
        } else {
            let mut cmd = Command::new(program);
            cmd.args(args);
            spawn_detached(&mut cmd).with_context(|| format!("launching {}", self.name))
        }
    }
}

/// Spawn any command string detached from the panel (for quick actions or fallback pins).
pub fn launch_command_line(cmdline: &str) -> Result<()> {
    let argv = parse_exec_line(cmdline);
    let Some((program, args)) = argv.split_first() else {
        anyhow::bail!("empty command line");
    };
    let mut cmd = Command::new(program);
    cmd.args(args);
    spawn_detached(&mut cmd).with_context(|| format!("launching `{cmdline}`"))
}

fn spawn_detached(cmd: &mut Command) -> Result<()> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _child = cmd.spawn()?;
    Ok(())
}

fn detect_terminal() -> String {
    for cand in [
        "x-terminal-emulator",
        "gnome-terminal",
        "xfce4-terminal",
        "mate-terminal",
        "alacritty",
        "kitty",
        "xterm",
    ] {
        if command_exists(cand) {
            return cand.to_string();
        }
    }
    "xterm".to_string()
}

fn command_exists(bin: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|d| d.join(bin).is_file())
}

/// Resolve a best-matching desktop icon name for an X11 `WM_CLASS` (used when
/// a window provides no `_NET_WM_ICON` property).
#[must_use]
pub fn find_icon_for_wm_class<'a>(apps: &'a [DesktopApp], wm_class: &str) -> Option<&'a str> {
    let key = wm_class.trim().to_ascii_lowercase();
    if key.is_empty() {
        return None;
    }
    // 1. Exact ID or ID suffix match (e.g. `org.gnome.Terminal` matches `gnome-terminal` or `terminal`)
    for app in apps {
        let id = app.id.to_ascii_lowercase();
        let tail = id.rsplit('.').next().unwrap_or(&id);
        if id == key || tail == key {
            if let Some(icon) = app.icon.as_deref() {
                return Some(icon);
            }
        }
    }
    // 2. Executable basename or display name match
    for app in apps {
        let exec_bin = app
            .exec
            .split_whitespace()
            .next()
            .and_then(|s| s.rsplit('/').next())
            .unwrap_or("")
            .to_ascii_lowercase();
        if exec_bin == key
            || app.name.to_ascii_lowercase() == key
            || exec_bin.contains(&key)
            || app.id.to_ascii_lowercase().contains(&key)
        {
            if let Some(icon) = app.icon.as_deref() {
                return Some(icon);
            }
        }
    }
    None
}

/// Discover all visible desktop apps on the system, deduplicated by desktop ID
/// (user overrides in `~/.local/share/applications` take precedence over `/usr/share`).
#[must_use]
pub fn discover_apps() -> Vec<DesktopApp> {
    let locale = current_locale();
    let dirs = application_dirs();
    discover_apps_in(&dirs, locale.as_deref())
}

/// Fast modification-time fingerprint of all XDG application directories.
/// Lets the panel skip expensive `.desktop` rescans unless an app was installed/removed.
#[must_use]
pub fn application_dirs_mtime_signature() -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::time::UNIX_EPOCH;

    let mut hasher = DefaultHasher::new();
    for dir in application_dirs() {
        dir.hash(&mut hasher);
        if let Ok(meta) = std::fs::metadata(&dir) {
            if let Ok(mtime) = meta.modified() {
                if let Ok(dur) = mtime.duration_since(UNIX_EPOCH) {
                    dur.as_secs().hash(&mut hasher);
                    dur.subsec_nanos().hash(&mut hasher);
                }
            }
        }
    }
    hasher.finish()
}

/// Non-blocking background `.desktop` app catalog watcher.
/// Checks directory mtimes every 10s (microseconds) and rescans off the UI thread ONLY on change.
pub struct AppCatalogWorker {
    latest: std::sync::Arc<std::sync::Mutex<std::sync::Arc<Vec<DesktopApp>>>>,
    generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    tx: std::sync::mpsc::Sender<bool>,
}

impl AppCatalogWorker {
    #[must_use]
    pub fn start() -> Self {
        let initial = std::sync::Arc::new(discover_apps());
        let initial_sig = application_dirs_mtime_signature();
        let latest = std::sync::Arc::new(std::sync::Mutex::new(initial));
        let generation = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<bool>();

        let latest_bg = std::sync::Arc::clone(&latest);
        let gen_bg = std::sync::Arc::clone(&generation);
        let stop_bg = std::sync::Arc::clone(&stop);

        let _ = std::thread::Builder::new()
            .name("sp-apps".into())
            .spawn(move || {
                let mut sig = initial_sig;
                while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                    let forced = match rx.recv_timeout(std::time::Duration::from_secs(10)) {
                        Ok(true) => true,
                        Ok(false) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => false,
                    };
                    let next_sig = application_dirs_mtime_signature();
                    if forced || next_sig != sig {
                        sig = next_sig;
                        let apps = std::sync::Arc::new(discover_apps());
                        if let Ok(mut guard) = latest_bg.lock() {
                            *guard = apps;
                            gen_bg.fetch_add(1, std::sync::atomic::Ordering::Release);
                        }
                    }
                }
            });

        Self {
            latest,
            generation,
            stop,
            tx,
        }
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Acquire)
    }

    #[must_use]
    pub fn apps(&self) -> std::sync::Arc<Vec<DesktopApp>> {
        self.latest
            .lock()
            .map(|g| std::sync::Arc::clone(&g))
            .unwrap_or_else(|_| std::sync::Arc::new(Vec::new()))
    }

    pub fn force_refresh(&self) {
        let _ = self.tx.send(true);
    }

    pub fn stop(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = self.tx.send(false);
    }
}

impl Drop for AppCatalogWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Pure discovery over explicit directories (testable without scanning `/usr`).
#[must_use]
pub fn discover_apps_in(dirs: &[PathBuf], locale: Option<&str>) -> Vec<DesktopApp> {
    // Earlier dirs win (user dir overrides system dir).
    let mut by_id: BTreeMap<String, Option<DesktopApp>> = BTreeMap::new();

    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("desktop") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let id = stem.to_string();
            if by_id.contains_key(&id) {
                continue;
            }
            if let Ok(raw) = std::fs::read_to_string(&path) {
                let parsed = parse_desktop_file(&id, &path, &raw, locale);
                // Store `None` if explicitly Hidden/NoDisplay so a higher-priority
                // user override suppresses a system entry cleanly.
                by_id.insert(id, parsed);
            }
        }
    }

    let mut apps: Vec<DesktopApp> = by_id.into_values().flatten().collect();
    apps.sort_by_key(|a| a.name.to_lowercase());
    apps
}

/// Resolve a pinned app identifier (desktop ID, partial name, or executable name).
#[must_use]
pub fn resolve_pinned(apps: &[DesktopApp], spec: &str) -> Option<DesktopApp> {
    let trimmed = spec.trim().trim_end_matches(".desktop");
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    // 1. Exact desktop ID match
    if let Some(a) = apps.iter().find(|a| a.id.eq_ignore_ascii_case(trimmed)) {
        return Some(a.clone());
    }
    // 2. Suffix / partial ID match (e.g. `terminal` -> `org.gnome.Terminal`)
    if let Some(a) = apps
        .iter()
        .find(|a| a.id.to_ascii_lowercase().ends_with(&format!(".{lower}")))
    {
        return Some(a.clone());
    }
    // 3. Name or Exec match
    if let Some(a) = apps.iter().find(|a| {
        a.name.to_ascii_lowercase() == lower
            || parse_exec_line(&a.exec)
                .first()
                .is_some_and(|p| Path::new(p).file_name().and_then(|n| n.to_str()) == Some(trimmed))
    }) {
        return Some(a.clone());
    }
    // 4. Direct executable fallback on PATH
    if command_exists(trimmed) {
        return Some(DesktopApp {
            id: trimmed.to_string(),
            name: capitalize(trimmed),
            generic_name: None,
            comment: None,
            exec: trimmed.to_string(),
            icon: Some(trimmed.to_string()),
            categories: vec!["Utility".to_string()],
            terminal: false,
            desktop_file: PathBuf::new(),
        });
    }
    None
}

/// Fuzzy-filter desktop applications for the interactive launcher.
#[must_use]
pub fn filter_apps<'a>(apps: &'a [DesktopApp], query: &str) -> Vec<&'a DesktopApp> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return apps.iter().collect();
    }
    let mut scored: Vec<(u8, &'a DesktopApp)> = apps
        .iter()
        .filter_map(|app| {
            let name = app.name.to_ascii_lowercase();
            let id = app.id.to_ascii_lowercase();
            let comment = app
                .comment
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase();
            let generic = app
                .generic_name
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase();

            if name.starts_with(&q) {
                Some((0, app))
            } else if name.contains(&q) {
                Some((1, app))
            } else if id.contains(&q) || generic.contains(&q) {
                Some((2, app))
            } else if comment.contains(&q) || subseq_match(&q, &name) {
                Some((3, app))
            } else {
                None
            }
        })
        .collect();
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.name.to_lowercase().cmp(&b.1.name.to_lowercase()))
    });
    scored.into_iter().map(|(_, a)| a).collect()
}

/// Resolve an icon name (e.g. `firefox-esr`, `utilities-terminal`) to a PNG path if present.
#[must_use]
pub fn resolve_icon_png(icon: &str) -> Option<PathBuf> {
    let p = Path::new(icon);
    if p.is_absolute() && p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("png") {
        return Some(p.to_path_buf());
    }
    let stem = icon.strip_suffix(".png").unwrap_or(icon);
    let mut roots = vec![
        PathBuf::from("/usr/share/icons"),
        PathBuf::from("/usr/share/pixmaps"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        roots.insert(0, PathBuf::from(home).join(".local/share/icons"));
    }

    let themes = ["hicolor", "Papirus", "Adwaita", "Yaru", "gnome"];
    let sizes = ["32x32", "24x24", "48x48", "22x22", "64x64", "16x16"];
    let cats = ["apps", "places", "devices", "categories", "status"];

    for root in &roots {
        let direct = root.join(format!("{stem}.png"));
        if direct.is_file() {
            return Some(direct);
        }
        for theme in &themes {
            for size in &sizes {
                for cat in &cats {
                    let cand = root
                        .join(theme)
                        .join(size)
                        .join(cat)
                        .join(format!("{stem}.png"));
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
            }
        }
    }
    None
}

/// Parse an XDG `Exec=` string into argv, stripping `%f`/`%F`/`%u`/`%U`/`%i`/`%c`/`%k`.
#[must_use]
pub fn parse_exec_line(exec: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;

    for ch in exec.chars() {
        if escape {
            current.push(ch);
            escape = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escape = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }

    tokens
        .into_iter()
        .filter(|t| {
            !matches!(
                t.as_str(),
                "%f" | "%F" | "%u" | "%U" | "%d" | "%D" | "%n" | "%N" | "%i" | "%c" | "%k" | "%v" | "%m"
            )
        })
        .collect()
}

/// Parse a `.desktop` file's `[Desktop Entry]` section. Returns `None` if hidden,
/// `NoDisplay=true`, or not `Type=Application`.
#[must_use]
pub fn parse_desktop_file(
    id: &str,
    path: &Path,
    content: &str,
    locale: Option<&str>,
) -> Option<DesktopApp> {
    let mut in_entry = false;
    let mut fields: BTreeMap<String, String> = BTreeMap::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_entry = trimmed == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            fields
                .entry(k.trim().to_string())
                .or_insert_with(|| v.trim().to_string());
        }
    }

    if fields.get("Type").map(String::as_str) != Some("Application") {
        return None;
    }
    if fields.get("NoDisplay").is_some_and(|v| v.eq_ignore_ascii_case("true"))
        || fields.get("Hidden").is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    let exec = fields.get("Exec")?.clone();
    if exec.trim().is_empty() {
        return None;
    }

    let name = localized_field(&fields, "Name", locale)?;
    let generic_name = localized_field(&fields, "GenericName", locale);
    let comment = localized_field(&fields, "Comment", locale);
    let icon = fields.get("Icon").cloned().filter(|s| !s.is_empty());
    let terminal = fields
        .get("Terminal")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let categories = fields
        .get("Categories")
        .map(|s| {
            s.split(';')
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    Some(DesktopApp {
        id: id.to_string(),
        name,
        generic_name,
        comment,
        exec,
        icon,
        categories,
        terminal,
        desktop_file: path.to_path_buf(),
    })
}

fn localized_field(
    fields: &BTreeMap<String, String>,
    key: &str,
    locale: Option<&str>,
) -> Option<String> {
    if let Some(loc) = locale {
        let base = loc.split('.').next().unwrap_or(loc);
        if let Some(v) = fields.get(&format!("{key}[{base}]")) {
            return Some(v.clone());
        }
        if let Some((lang, _)) = base.split_once('_') {
            if let Some(v) = fields.get(&format!("{key}[{lang}]")) {
                return Some(v.clone());
            }
        }
    }
    fields.get(key).cloned()
}

fn current_locale() -> Option<String> {
    std::env::var("LC_ALL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("LC_MESSAGES").ok().filter(|s| !s.is_empty()))
        .or_else(|| std::env::var("LANG").ok().filter(|s| !s.is_empty()))
}

fn application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join(".local/share/applications"));
        dirs.push(home.join(".local/share/flatpak/exports/share/applications"));
    }
    dirs.push(PathBuf::from("/usr/local/share/applications"));
    dirs.push(PathBuf::from("/usr/share/applications"));
    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    dirs
}

fn subseq_match(needle: &str, haystack: &str) -> bool {
    let mut h = haystack.chars();
    for c in needle.chars() {
        if !h.any(|hc| hc == c) {
            return false;
        }
    }
    true
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_desktop_file_with_locale_and_strips_exec_codes() {
        let raw = r#"
[Desktop Entry]
Type=Application
Name=Firefox ESR
Name[zh_CN]=火狐浏览器
Comment=Browse the Web
Exec=/usr/lib/firefox-esr/firefox-esr --new-window %u
Icon=firefox-esr
Categories=Network;WebBrowser;
"#;
        let app = parse_desktop_file(
            "firefox-esr",
            Path::new("/usr/share/applications/firefox-esr.desktop"),
            raw,
            Some("zh_CN.UTF-8"),
        )
        .unwrap();
        assert_eq!(app.name, "火狐浏览器");
        assert_eq!(app.primary_category(), "Internet");
        assert_eq!(
            parse_exec_line(&app.exec),
            vec!["/usr/lib/firefox-esr/firefox-esr", "--new-window"]
        );
    }

    #[test]
    fn hidden_user_override_masks_system_entry() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user");
        let sys = dir.path().join("sys");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&sys).unwrap();

        std::fs::write(
            sys.join("foo.desktop"),
            "[Desktop Entry]\nType=Application\nName=Foo\nExec=foo\n",
        )
        .unwrap();
        std::fs::write(
            user.join("foo.desktop"),
            "[Desktop Entry]\nType=Application\nName=Foo\nExec=foo\nHidden=true\n",
        )
        .unwrap();

        let apps = discover_apps_in(&[user, sys], None);
        assert!(apps.is_empty());
    }
}
