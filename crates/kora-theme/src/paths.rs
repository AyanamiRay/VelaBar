//! Unified XDG filesystem layout for the entire **Kora Desktop Ecosystem**.
//!
//! - Config: `~/.config/kora/` (`bar.toml`, `shell.toml`, `hosts.toml`, `theme.toml`, `ai.toml`, `widgets.toml`, `snippets.toml`)
//! - Runtime & IPC: `$XDG_RUNTIME_DIR/kora/` (strict `0700`, namespaced by `$WAYLAND_DISPLAY`)
//! - Shared cache: `$XDG_CACHE_HOME/kora/` (`font_paths.cache`, atomic `icons.atlas`)
//! - Data: `~/.local/share/kora/` (`vault.enc`, `ai_history.jsonl`, `logs/`)

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

#[derive(Debug, Clone)]
pub struct KoraPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub home_dir: PathBuf,
    pub wayland_display: String,
}

impl KoraPaths {
    pub fn discover() -> Result<Self> {
        let home_dir = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .context("HOME environment variable is unset")?;

        let wayland_display = sanitize_display_name(
            &std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".to_string()),
        );

        if let Some(root) = std::env::var_os("KORA_HOME").filter(|v| !v.is_empty()) {
            let root = PathBuf::from(root);
            return Ok(Self {
                config_dir: root.join("config"),
                data_dir: root.join("data"),
                state_dir: root.join("state"),
                cache_dir: root.join("cache"),
                runtime_dir: root.join("run"),
                home_dir,
                wayland_display,
            });
        }

        let config_base = env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home_dir.join(".config"));
        let data_base =
            env_path("XDG_DATA_HOME").unwrap_or_else(|| home_dir.join(".local/share"));
        let state_base =
            env_path("XDG_STATE_HOME").unwrap_or_else(|| home_dir.join(".local/state"));
        let cache_base = env_path("XDG_CACHE_HOME").unwrap_or_else(|| home_dir.join(".cache"));
        let runtime_dir = env_path("XDG_RUNTIME_DIR")
            .map(|p| p.join("kora"))
            .unwrap_or_else(|| state_base.join("kora/run"));

        Ok(Self {
            config_dir: config_base.join("kora"),
            data_dir: data_base.join("kora"),
            state_dir: state_base.join("kora"),
            cache_dir: cache_base.join("kora"),
            runtime_dir,
            home_dir,
            wayland_display,
        })
    }

    #[must_use]
    pub fn under(root: &Path) -> Self {
        Self {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            cache_dir: root.join("cache"),
            runtime_dir: root.join("run"),
            home_dir: root.join("home"),
            wayland_display: "wayland-test".to_string(),
        }
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [
            &self.config_dir,
            &self.themes_dir(),
            &self.data_dir,
            &self.state_dir,
            &self.logs_dir(),
            &self.cache_dir,
            &self.runtime_dir,
            &self.edit_tmpfs_dir(),
        ] {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating {}", dir.display()))?;
        }
        enforce_mode_0700(&self.runtime_dir)?;
        enforce_mode_0700(&self.edit_tmpfs_dir())?;
        Ok(())
    }

    #[must_use]
    pub fn bar_config(&self) -> PathBuf {
        self.config_dir.join("bar.toml")
    }
    #[must_use]
    pub fn shell_config(&self) -> PathBuf {
        self.config_dir.join("shell.toml")
    }
    #[must_use]
    pub fn hosts_config(&self) -> PathBuf {
        self.config_dir.join("hosts.toml")
    }
    #[must_use]
    pub fn theme_config(&self) -> PathBuf {
        self.config_dir.join("theme.toml")
    }
    #[must_use]
    pub fn ai_config(&self) -> PathBuf {
        self.config_dir.join("ai.toml")
    }
    #[must_use]
    pub fn widgets_config(&self) -> PathBuf {
        self.config_dir.join("widgets.toml")
    }
    #[must_use]
    pub fn snippets_config(&self) -> PathBuf {
        self.config_dir.join("snippets.toml")
    }
    #[must_use]
    pub fn sessions_file(&self) -> PathBuf {
        self.state_dir.join("sessions.toml")
    }
    #[must_use]
    pub fn themes_dir(&self) -> PathBuf {
        self.config_dir.join("themes")
    }
    #[must_use]
    pub fn vault_file(&self) -> PathBuf {
        self.data_dir.join("vault.enc")
    }
    #[must_use]
    pub fn ai_history_file(&self) -> PathBuf {
        self.data_dir.join("ai_history.jsonl")
    }
    #[must_use]
    pub fn logs_dir(&self) -> PathBuf {
        self.state_dir.join("logs")
    }
    #[must_use]
    pub fn font_cache_file(&self) -> PathBuf {
        self.cache_dir.join("font_paths.cache")
    }
    #[must_use]
    pub fn icon_atlas_file(&self) -> PathBuf {
        self.cache_dir.join("icons.atlas")
    }
    #[must_use]
    pub fn edit_tmpfs_dir(&self) -> PathBuf {
        self.runtime_dir.join("edit")
    }
    #[must_use]
    pub fn ssh_mux_pattern(&self) -> PathBuf {
        self.runtime_dir.join("ssh-mux-%C")
    }
    #[must_use]
    pub fn bus_socket(&self) -> PathBuf {
        self.runtime_dir
            .join(format!("kora-bus-{}.sock", self.wayland_display))
    }
    #[must_use]
    pub fn component_socket(&self, component: &str) -> PathBuf {
        self.runtime_dir
            .join(format!("{component}-{}.sock", self.wayland_display))
    }
    #[must_use]
    pub fn component_lock(&self, component: &str) -> PathBuf {
        self.runtime_dir
            .join(format!("{component}-{}.lock", self.wayland_display))
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[must_use]
pub fn sanitize_display_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("wayland-0").trim();
    let cleaned: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    if cleaned.is_empty() {
        "wayland-0".to_string()
    } else {
        cleaned
    }
}

fn enforce_mode_0700(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", dir.display()))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_isolated_kora_paths_with_session_sockets() {
        let dir = tempfile::tempdir().unwrap();
        let p = KoraPaths::under(dir.path());
        p.ensure_dirs().unwrap();
        assert!(p.bus_socket().ends_with("kora-bus-wayland-test.sock"));
        assert!(p.icon_atlas_file().ends_with("icons.atlas"));
        assert!(p.edit_tmpfs_dir().is_dir());
    }
}
