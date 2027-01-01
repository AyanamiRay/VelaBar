//! XDG-compliant filesystem layout for `smooth-panel`.
//!
//! Setting `SMOOTH_PANEL_HOME` isolates every config, state, lock, log, and
//! socket path under a single root directory — useful for tests and parallel
//! development instances.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Resolved filesystem paths for a `smooth-panel` instance.
#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub home_dir: PathBuf,
}

impl AppPaths {
    /// Discover paths from the current process environment.
    pub fn discover() -> Result<Self> {
        let home_dir = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .context("HOME environment variable is unset")?;

        if let Some(root) = std::env::var_os("SMOOTH_PANEL_HOME").filter(|v| !v.is_empty()) {
            let root = PathBuf::from(root);
            return Ok(Self {
                config_dir: root.join("config"),
                state_dir: root.join("state"),
                runtime_dir: root.join("run"),
                home_dir,
            });
        }

        let config_base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir.join(".config"));

        let state_base = std::env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir.join(".local").join("state"));

        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(|p| PathBuf::from(p).join("smooth-panel"))
            .unwrap_or_else(|| state_base.join("smooth-panel").join("run"));

        Ok(Self {
            config_dir: config_base.join("smooth-panel"),
            state_dir: state_base.join("smooth-panel"),
            runtime_dir,
            home_dir,
        })
    }

    /// Build isolated paths under a custom directory (primarily for tests).
    #[must_use]
    pub fn under(root: &Path) -> Self {
        Self {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            runtime_dir: root.join("run"),
            home_dir: root.join("home"),
        }
    }

    /// Ensure config, state, logs, and runtime directories exist.
    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [&self.config_dir, &self.state_dir, &self.logs_dir(), &self.runtime_dir] {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating directory {}", dir.display()))?;
        }
        Ok(())
    }

    #[must_use]
    pub fn settings_file(&self) -> PathBuf {
        self.config_dir.join("settings.toml")
    }

    #[must_use]
    pub fn themes_dir(&self) -> PathBuf {
        self.config_dir.join("themes")
    }

    #[must_use]
    pub fn widgets_file(&self) -> PathBuf {
        self.config_dir.join("widgets.toml")
    }

    #[must_use]
    pub fn logs_dir(&self) -> PathBuf {
        self.state_dir.join("logs")
    }

    #[must_use]
    pub fn panel_log(&self) -> PathBuf {
        self.logs_dir().join("panel.log")
    }

    #[must_use]
    pub fn supervisor_log(&self) -> PathBuf {
        self.logs_dir().join("supervisor.log")
    }

    #[must_use]
    pub fn panel_lock_file(&self) -> PathBuf {
        self.state_dir.join("panel.lock")
    }

    #[must_use]
    pub fn supervisor_lock_file(&self) -> PathBuf {
        self.state_dir.join("supervisor.lock")
    }

    #[must_use]
    pub fn pid_file(&self) -> PathBuf {
        self.state_dir.join("smooth-panel.pid")
    }

    #[must_use]
    pub fn socket_path(&self) -> PathBuf {
        self.runtime_dir.join("panel.sock")
    }

    #[must_use]
    pub fn gnome_backup_file(&self) -> PathBuf {
        self.state_dir.join("gnome-panel-backup.json")
    }

    #[must_use]
    pub fn autostart_dir(&self) -> PathBuf {
        if let Some(cfg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            PathBuf::from(cfg).join("autostart")
        } else {
            self.home_dir.join(".config").join("autostart")
        }
    }

    #[must_use]
    pub fn autostart_desktop_file(&self) -> PathBuf {
        self.autostart_dir().join("smooth-panel.desktop")
    }

    #[must_use]
    pub fn systemd_user_dir(&self) -> PathBuf {
        if let Some(cfg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            PathBuf::from(cfg).join("systemd").join("user")
        } else {
            self.home_dir.join(".config").join("systemd").join("user")
        }
    }

    #[must_use]
    pub fn systemd_user_unit_file(&self) -> PathBuf {
        self.systemd_user_dir().join("smooth-panel.service")
    }

    #[must_use]
    pub fn user_applications_dir(&self) -> PathBuf {
        if let Some(data) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            PathBuf::from(data).join("applications")
        } else {
            self.home_dir.join(".local").join("share").join("applications")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_creates_isolated_tree() {
        let dir = tempfile::tempdir().unwrap();
        let p = AppPaths::under(dir.path());
        p.ensure_dirs().unwrap();
        assert!(p.config_dir.is_dir());
        assert!(p.state_dir.is_dir());
        assert!(p.logs_dir().is_dir());
        assert!(p.runtime_dir.is_dir());
        assert!(p.settings_file().ends_with("settings.toml"));
        assert!(p.socket_path().ends_with("panel.sock"));
    }
}
