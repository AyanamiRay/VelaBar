//! Zero-bug Debian boot autostart & service management for `smooth-panel`.
//!
//! Directly modeled on `SmooAI/smooth`'s `th service` UX, engineered specifically
//! for Linux desktop panels so boot autostart NEVER hits classic bugs:
//!
//! 1. **XDG Autostart (`~/.config/autostart/smooth-panel.desktop`)** with
//!    `X-GNOME-Autostart-Phase=Panel` — launches in the exact panel phase on GNOME
//!    Flashback, XFCE, MATE, LXDE, Openbox, Cinnamon, and KDE.
//! 2. **systemd user service (`~/.config/systemd/user/smooth-panel.service`)** bound
//!    strictly to `PartOf=graphical-session.target`, `After=graphical-session.target`,
//!    and `WantedBy=graphical-session.target` (NEVER `default.target`, which crashes on
//!    SSH/TTY logins before Xorg starts!).
//! 3. **`--wait-display`** in `ExecStart`/`Exec` — waits patiently for `DISPLAY` &
//!    X11 socket readiness at login instead of crash-looping during early session init.
//! 4. **Kernel `flock` single-instance lock** — even if both XDG autostart and systemd
//!    trigger at login, the second invocation sees the live lock and exits `0` cleanly!

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::paths::AppPaths;

pub const UNIT_NAME: &str = "smooth-panel.service";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutostartMode {
    /// Installs XDG autostart (works on every Debian DE) AND enables the systemd
    /// `graphical-session.target` unit when systemd user manager is active.
    Auto,
    /// Only install `~/.config/autostart/smooth-panel.desktop`.
    Xdg,
    /// Only install `~/.config/systemd/user/smooth-panel.service`.
    Systemd,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub xdg_autostart_installed: bool,
    pub xdg_autostart_path: PathBuf,
    pub xdg_exec_valid: bool,
    pub systemd_unit_installed: bool,
    pub systemd_unit_path: PathBuf,
    pub systemd_available: bool,
    pub systemd_enabled: bool,
    pub systemd_active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallReport {
    pub installed_xdg: Option<PathBuf>,
    pub installed_systemd: Option<PathBuf>,
    pub systemd_enabled: bool,
    pub notes: Vec<String>,
}

/// Render the XDG autostart `.desktop` entry.
/// Uses `X-GNOME-Autostart-Phase=Panel` so GNOME Flashback launches us in the
/// native panel startup slot right where `gnome-panel` used to live.
#[must_use]
pub fn render_xdg_desktop(exe: &Path) -> String {
    let exe_str = exe.display();
    format!(
        "\
[Desktop Entry]
Type=Application
Version=1.0
Name=Smooth Panel
Comment=Fast Rust taskbar manager replacing gnome-panel
Exec={exe_str} up --wait-display
TryExec={exe_str}
Icon=smooth-panel
Terminal=false
NoDisplay=true
StartupNotify=false
X-GNOME-Autostart-enabled=true
X-GNOME-Autostart-Phase=Panel
X-GNOME-AutoRestart=false
X-MATE-Autostart-Phase=Panel
"
    )
}

/// Render the systemd `--user` unit bound safely to `graphical-session.target`.
#[must_use]
pub fn render_systemd_unit(exe: &Path, log_path: &Path) -> String {
    let exe_str = exe.display();
    let log_str = log_path.display();
    format!(
        "\
[Unit]
Description=Smooth Panel — Rust Debian taskbar manager
Documentation=https://github.com/AyanamiRay/gnome-smooth-panel
PartOf=graphical-session.target
After=graphical-session.target
StartLimitIntervalSec=120
StartLimitBurst=10

[Service]
Type=simple
ExecStart={exe_str} up --foreground --wait-display
WorkingDirectory=%h
Restart=on-failure
RestartSec=2s
TimeoutStopSec=6s
StandardOutput=append:{log_str}
StandardError=append:{log_str}

[Install]
WantedBy=graphical-session.target
"
    )
}

/// Inspect installed autostart artifacts and systemd state.
#[must_use]
pub fn inspect(paths: &AppPaths) -> ServiceStatus {
    let xdg_path = paths.autostart_desktop_file();
    let unit_path = paths.systemd_user_unit_file();

    let xdg_autostart_installed = xdg_path.is_file();
    let xdg_exec_valid = std::fs::read_to_string(&xdg_path)
        .ok()
        .and_then(|raw| {
            raw.lines()
                .find_map(|l| l.strip_prefix("TryExec="))
                .map(|p| Path::new(p.trim()).is_file())
        })
        .unwrap_or(false);

    let systemd_available = is_systemd_user_available();
    let systemd_enabled = systemd_available
        && Command::new("systemctl")
            .args(["--user", "is-enabled", UNIT_NAME])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
    let systemd_active = systemd_available
        && Command::new("systemctl")
            .args(["--user", "is-active", UNIT_NAME])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());

    ServiceStatus {
        xdg_autostart_installed,
        xdg_autostart_path: xdg_path,
        xdg_exec_valid,
        systemd_unit_installed: unit_path.is_file(),
        systemd_unit_path: unit_path,
        systemd_available,
        systemd_enabled,
        systemd_active,
    }
}

/// Idempotently install boot autostart for `exe`.
pub fn install(paths: &AppPaths, exe: &Path, mode: AutostartMode) -> Result<InstallReport> {
    paths.ensure_dirs()?;

    // Canonicalize so a symlink or relative path stays valid after reboot.
    let canonical_exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());

    let mut report = InstallReport {
        installed_xdg: None,
        installed_systemd: None,
        systemd_enabled: false,
        notes: Vec::new(),
    };

    if matches!(mode, AutostartMode::Auto | AutostartMode::Xdg) {
        let xdg_path = paths.autostart_desktop_file();
        if let Some(parent) = xdg_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&xdg_path, render_xdg_desktop(&canonical_exe))
            .with_context(|| format!("writing {}", xdg_path.display()))?;
        report.installed_xdg = Some(xdg_path);
    }

    if matches!(mode, AutostartMode::Auto | AutostartMode::Systemd) {
        let unit_path = paths.systemd_user_unit_file();
        if let Some(parent) = unit_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let unit_body = render_systemd_unit(&canonical_exe, &paths.supervisor_log());
        std::fs::write(&unit_path, unit_body)
            .with_context(|| format!("writing {}", unit_path.display()))?;
        report.installed_systemd = Some(unit_path);

        if is_systemd_user_available() {
            let _ = run_systemctl(&["--user", "daemon-reload"]);
            if run_systemctl(&["--user", "enable", UNIT_NAME]).is_ok() {
                report.systemd_enabled = true;
            } else {
                report.notes.push(
                    "systemd unit written, but `systemctl --user enable` did not succeed (XDG autostart still works).".into()
                );
            }
        } else {
            report.notes.push(
                "systemd --user is not active in this shell; XDG autostart will start smooth-panel at desktop login.".into()
            );
        }
    }

    Ok(report)
}

/// Remove both XDG autostart and systemd user service artifacts cleanly.
pub fn uninstall(paths: &AppPaths) -> Result<Vec<String>> {
    let mut removed = Vec::new();

    let xdg_path = paths.autostart_desktop_file();
    if xdg_path.is_file() {
        std::fs::remove_file(&xdg_path)
            .with_context(|| format!("removing {}", xdg_path.display()))?;
        removed.push(format!("removed {}", xdg_path.display()));
    }

    let unit_path = paths.systemd_user_unit_file();
    if is_systemd_user_available() {
        let _ = run_systemctl(&["--user", "disable", "--now", UNIT_NAME]);
    }
    if unit_path.is_file() {
        std::fs::remove_file(&unit_path)
            .with_context(|| format!("removing {}", unit_path.display()))?;
        removed.push(format!("removed {}", unit_path.display()));
        if is_systemd_user_available() {
            let _ = run_systemctl(&["--user", "daemon-reload"]);
        }
    }

    Ok(removed)
}

/// Check whether `systemctl --user` is reachable in this session.
#[must_use]
pub fn is_systemd_user_available() -> bool {
    Command::new("systemctl")
        .args(["--user", "show-environment"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn run_systemctl(args: &[&str]) -> Result<()> {
    let out = Command::new("systemctl")
        .args(args)
        .output()
        .context("spawning systemctl")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("systemctl {} failed: {}", args.join(" "), stderr.trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdg_desktop_uses_panel_phase_and_wait_display() {
        let body = render_xdg_desktop(Path::new("/usr/bin/smooth-panel"));
        assert!(body.contains("Exec=/usr/bin/smooth-panel up --wait-display"));
        assert!(body.contains("X-GNOME-Autostart-Phase=Panel"));
        assert!(body.contains("X-GNOME-Autostart-enabled=true"));
        assert!(body.contains("TryExec=/usr/bin/smooth-panel"));
    }

    #[test]
    fn systemd_unit_binds_to_graphical_session_not_default_target() {
        let body = render_systemd_unit(
            Path::new("/usr/bin/smooth-panel"),
            Path::new("/home/u/.local/state/smooth-panel/logs/supervisor.log"),
        );
        assert!(body.contains("PartOf=graphical-session.target"));
        assert!(body.contains("After=graphical-session.target"));
        assert!(body.contains("WantedBy=graphical-session.target"));
        assert!(!body.contains("WantedBy=default.target"));
        assert!(body.contains("--foreground --wait-display"));
        assert!(body.contains("Restart=on-failure"));
    }
}
