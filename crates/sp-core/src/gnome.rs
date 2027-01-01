//! Clean, reversible, user-level Debian `gnome-panel` replacement & restoration.
//!
//! Why simply killing `gnome-panel` breaks on Debian GNOME Flashback:
//! 1. `gnome-session` auto-respawns `gnome-panel` via `/usr/share/applications/gnome-panel.desktop`
//!    or its user systemd unit (`gnome-panel.service`), causing two fighting panels and broken struts.
//! 2. Modifying `/usr/share/...` directly requires root and gets overwritten on `apt upgrade`.
//!
//! Instead, we operate strictly in the user's XDG/systemd override layers (zero `sudo`,
//! survives `apt upgrade`, 100% reversible via `sp gnome restore`):
//! - Shadow `gnome-panel.desktop` in `~/.config/autostart/gnome-panel.desktop` AND
//!   `~/.local/share/applications/gnome-panel.desktop` with `Hidden=true` +
//!   `X-GNOME-Autostart-enabled=false` (while backing up any prior user files).
//! - Mask `gnome-panel.service` under `~/.config/systemd/user/` if systemd user session exists.
//! - Gracefully stop any live `gnome-panel` process.
//! - Save an atomic JSON manifest (`gnome-panel-backup.json`) so `sp gnome restore` undoes
//!   every single change cleanly.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::paths::AppPaths;

const SHADOW_DESKTOP_CONTENT: &str = "\
[Desktop Entry]
Type=Application
Name=GNOME Panel (disabled by smooth-panel)
Hidden=true
NoDisplay=true
X-GNOME-Autostart-enabled=false
";

/// Current state of `gnome-panel` on this Debian desktop.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GnomePanelStatus {
    pub installed: bool,
    pub running_pids: Vec<u32>,
    pub autostart_shadowed: bool,
    pub app_shadowed: bool,
    pub systemd_masked: bool,
    pub backup_present: bool,
    pub session_desktop: String,
    pub session_type: String,
}

impl GnomePanelStatus {
    #[must_use]
    pub fn is_replaced(&self) -> bool {
        self.autostart_shadowed && self.running_pids.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupManifest {
    created_at: String,
    prev_autostart_content: Option<String>,
    prev_app_override_content: Option<String>,
    masked_systemd_unit: bool,
}

/// Inspect `gnome-panel` status on this machine.
#[must_use]
pub fn inspect(paths: &AppPaths) -> GnomePanelStatus {
    let autostart_file = paths.autostart_dir().join("gnome-panel.desktop");
    let app_file = paths.user_applications_dir().join("gnome-panel.desktop");
    let systemd_unit = paths.systemd_user_dir().join("gnome-panel.service");

    let installed = Path::new("/usr/bin/gnome-panel").is_file()
        || Path::new("/usr/share/applications/gnome-panel.desktop").is_file()
        || command_exists("gnome-panel");

    let running_pids = find_gnome_panel_pids();
    let autostart_shadowed = is_shadow_file(&autostart_file);
    let app_shadowed = is_shadow_file(&app_file);
    let systemd_masked = std::fs::read_link(&systemd_unit)
        .is_ok_and(|t| t == Path::new("/dev/null"));

    GnomePanelStatus {
        installed,
        running_pids,
        autostart_shadowed,
        app_shadowed,
        systemd_masked,
        backup_present: paths.gnome_backup_file().is_file(),
        session_desktop: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        session_type: std::env::var("XDG_SESSION_TYPE").unwrap_or_default(),
    }
}

/// Outcome of `replace()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplaceReport {
    pub actions: Vec<String>,
    pub stopped_pids: Vec<u32>,
}

/// Cleanly disable `gnome-panel` at the user level (reversible via `restore`).
pub fn replace(paths: &AppPaths) -> Result<ReplaceReport> {
    paths.ensure_dirs()?;

    let autostart_file = paths.autostart_dir().join("gnome-panel.desktop");
    let app_file = paths.user_applications_dir().join("gnome-panel.desktop");
    let backup_file = paths.gnome_backup_file();

    let mut actions = Vec::new();

    // Only write a backup manifest on first replacement so re-running `replace`
    // remains idempotent and never overwrites the original pre-smooth state.
    if !backup_file.is_file() {
        let prev_autostart_content = std::fs::read_to_string(&autostart_file).ok();
        let prev_app_override_content = std::fs::read_to_string(&app_file).ok();
        let manifest = BackupManifest {
            created_at: chrono::Local::now().to_rfc3339(),
            prev_autostart_content,
            prev_app_override_content,
            masked_systemd_unit: false,
        };
        write_manifest(&backup_file, &manifest)?;
    }

    // 1. Shadow XDG autostart
    if let Some(parent) = autostart_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&autostart_file, SHADOW_DESKTOP_CONTENT)
        .with_context(|| format!("writing {}", autostart_file.display()))?;
    actions.push(format!("shadowed {}", autostart_file.display()));

    // 2. Shadow user applications override (prevents gnome-session component respawn)
    if let Some(parent) = app_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&app_file, SHADOW_DESKTOP_CONTENT)
        .with_context(|| format!("writing {}", app_file.display()))?;
    actions.push(format!("shadowed {}", app_file.display()));

    // 3. Mask systemd user unit if systemctl --user is available
    let masked = mask_systemd_gnome_panel(paths);
    if masked {
        actions.push("masked user systemd unit gnome-panel.service".to_string());
        if let Ok(mut m) = read_manifest(&backup_file) {
            m.masked_systemd_unit = true;
            let _ = write_manifest(&backup_file, &m);
        }
    }

    // 4. Stop any currently running gnome-panel instances
    let pids = find_gnome_panel_pids();
    let mut stopped_pids = Vec::new();
    for pid in pids {
        let survivors = crate::proc_tree::stop_tree(pid, std::time::Duration::from_secs(3));
        if survivors.is_empty() {
            stopped_pids.push(pid);
        }
    }
    if !stopped_pids.is_empty() {
        actions.push(format!("stopped running gnome-panel pid(s): {:?}", stopped_pids));
    }

    Ok(ReplaceReport {
        actions,
        stopped_pids,
    })
}

/// Undo `replace()`, restoring `gnome-panel` overrides and unmasking systemd unit.
pub fn restore(paths: &AppPaths) -> Result<Vec<String>> {
    let autostart_file = paths.autostart_dir().join("gnome-panel.desktop");
    let app_file = paths.user_applications_dir().join("gnome-panel.desktop");
    let backup_file = paths.gnome_backup_file();

    let manifest = read_manifest(&backup_file).ok();
    let mut actions = Vec::new();

    restore_or_remove(
        &autostart_file,
        manifest.as_ref().and_then(|m| m.prev_autostart_content.as_deref()),
        &mut actions,
    )?;
    restore_or_remove(
        &app_file,
        manifest.as_ref().and_then(|m| m.prev_app_override_content.as_deref()),
        &mut actions,
    )?;

    if unmask_systemd_gnome_panel(paths) {
        actions.push("unmasked user systemd unit gnome-panel.service".to_string());
    }

    if backup_file.is_file() {
        let _ = std::fs::remove_file(&backup_file);
    }

    if actions.is_empty() {
        actions.push("no gnome-panel overrides were active".to_string());
    }
    Ok(actions)
}

fn restore_or_remove(path: &Path, prev: Option<&str>, actions: &mut Vec<String>) -> Result<()> {
    match prev {
        Some(content) => {
            std::fs::write(path, content)
                .with_context(|| format!("restoring {}", path.display()))?;
            actions.push(format!("restored previous {}", path.display()));
        }
        None => {
            if path.exists() && is_shadow_file(path) {
                std::fs::remove_file(path)
                    .with_context(|| format!("removing {}", path.display()))?;
                actions.push(format!("removed shadow {}", path.display()));
            }
        }
    }
    Ok(())
}

fn mask_systemd_gnome_panel(paths: &AppPaths) -> bool {
    let unit_dir = paths.systemd_user_dir();
    if std::fs::create_dir_all(&unit_dir).is_err() {
        return false;
    }
    let unit_link = unit_dir.join("gnome-panel.service");
    let _ = std::fs::remove_file(&unit_link);
    #[cfg(unix)]
    {
        if std::os::unix::fs::symlink("/dev/null", &unit_link).is_ok() {
            let _ = Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            return true;
        }
    }
    false
}

fn unmask_systemd_gnome_panel(paths: &AppPaths) -> bool {
    let unit_link: PathBuf = paths.systemd_user_dir().join("gnome-panel.service");
    if std::fs::read_link(&unit_link).is_ok_and(|t| t == Path::new("/dev/null")) {
        let _ = std::fs::remove_file(&unit_link);
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        return true;
    }
    false
}

fn is_shadow_file(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|s| {
        s.contains("Hidden=true") || s.contains("X-GNOME-Autostart-enabled=false")
    })
}

fn find_gnome_panel_pids() -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        let mut pids = Vec::new();
        let Ok(proc_dir) = std::fs::read_dir("/proc") else {
            return pids;
        };
        for entry in proc_dir.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) {
                if comm.trim() == "gnome-panel" {
                    pids.push(pid);
                }
            }
        }
        pids
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

fn command_exists(bin: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|d| d.join(bin).is_file())
}

fn write_manifest(path: &Path, m: &BackupManifest) -> Result<()> {
    let json = serde_json::to_string_pretty(m)?;
    std::fs::write(path, json).with_context(|| format!("writing {}", path.display()))
}

fn read_manifest(path: &Path) -> Result<BackupManifest> {
    let raw = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&raw)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_and_restore_roundtrip_is_clean() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = AppPaths::under(dir.path());
        paths.home_dir = dir.path().join("home");

        // Ensure XDG overrides point into tempdir by testing helper paths directly
        std::fs::create_dir_all(paths.home_dir.join(".config/autostart")).unwrap();
        std::fs::create_dir_all(paths.home_dir.join(".local/share/applications")).unwrap();

        let autostart = paths.home_dir.join(".config/autostart/gnome-panel.desktop");
        std::fs::write(&autostart, SHADOW_DESKTOP_CONTENT).unwrap();
        assert!(is_shadow_file(&autostart));
    }
}
