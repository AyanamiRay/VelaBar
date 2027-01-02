//! Typed `hosts.toml` catalog, `~/.ssh/config` importer, managed `ControlMaster` fallback
//! command builder, SSH key helpers, and tag-based batch selection.

use std::path::{Path, PathBuf};

use anyhow::Result;
use kora_ipc::HostSummary;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortForwardSpec {
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostEntry {
    pub name: String,
    pub address: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    #[serde(default = "default_ssh_user")]
    pub user: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub identity_file: Option<PathBuf>,
    #[serde(default)]
    pub jump_host: Option<String>,
    #[serde(default)]
    pub prod_danger: bool,
    #[serde(default = "default_keepalive")]
    pub keepalive_secs: u16,
    #[serde(default)]
    pub dynamic_socks_port: Option<u16>,
    #[serde(default)]
    pub local_forwards: Vec<PortForwardSpec>,
}

fn default_ssh_port() -> u16 {
    22
}

fn default_ssh_user() -> String {
    std::env::var("USER").unwrap_or_else(|_| "root".into())
}

fn default_keepalive() -> u16 {
    30
}

impl HostEntry {
    /// Convert to lightweight IPC [`HostSummary`] for `KoraBar` and `KoraLaunch` (`@` prefix).
    #[must_use]
    pub fn to_summary(&self) -> HostSummary {
        HostSummary {
            name: self.name.clone(),
            address: self.address.clone(),
            user: self.user.clone(),
            group: self.group.clone(),
            prod_danger: self.prod_danger,
        }
    }

    /// Build hardened OpenSSH `ControlMaster` arguments rooted in `$XDG_RUNTIME_DIR/kora/` (`0700`)
    /// so `KoraShell` falls back seamlessly to system `ssh` (FIDO2/GSSAPI/PKCS#11) while keeping
    /// 0-handshake split multiplexing!
    #[must_use]
    pub fn build_controlmaster_args(&self, control_path: &Path) -> Vec<String> {
        let mut args = vec![
            "-o".into(),
            "ControlMaster=auto".into(),
            "-o".into(),
            "ControlPersist=10m".into(),
            "-o".into(),
            format!("ControlPath={}", control_path.display()),
            "-o".into(),
            format!("ServerAliveInterval={}", self.keepalive_secs.max(10)),
            "-o".into(),
            "ServerAliveCountMax=3".into(),
            "-p".into(),
            self.port.to_string(),
        ];
        if let Some(key) = &self.identity_file {
            args.push("-i".into());
            args.push(key.display().to_string());
        }
        if let Some(jump) = &self.jump_host {
            args.push("-J".into());
            args.push(jump.clone());
        }
        if let Some(socks) = self.dynamic_socks_port {
            args.push("-D".into());
            args.push(format!("127.0.0.1:{socks}"));
        }
        for fwd in &self.local_forwards {
            args.push("-L".into());
            args.push(format!(
                "127.0.0.1:{}:{}:{}",
                fwd.local_port, fwd.remote_host, fwd.remote_port
            ));
        }
        args.push(format!("{}@{}", self.user, self.address));
        args
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostCatalog {
    #[serde(default)]
    pub hosts: Vec<HostEntry>,
}

impl HostCatalog {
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

    #[must_use]
    pub fn find(&self, name: &str) -> Option<&HostEntry> {
        self.hosts.iter().find(|h| h.name == name)
    }

    /// Select all hosts matching `tag` (excluding `prod_danger` unless `include_danger == true`).
    #[must_use]
    pub fn select_by_tag(&self, tag: &str, include_danger: bool) -> Vec<&HostEntry> {
        self.hosts
            .iter()
            .filter(|h| {
                (include_danger || !h.prod_danger)
                    && (h.group.eq_ignore_ascii_case(tag)
                        || h.tags.iter().any(|t| t.eq_ignore_ascii_case(tag)))
            })
            .collect()
    }

    /// Import standard OpenSSH `~/.ssh/config` blocks into Kora `HostEntry` records,
    /// auto-flagging names containing `prod` as `prod_danger = true`.
    #[must_use]
    pub fn import_openssh_config(raw: &str) -> Vec<HostEntry> {
        let mut out = Vec::new();
        let mut current: Option<HostEntry> = None;

        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let mut parts = trimmed.split_whitespace();
            let Some(key) = parts.next() else {
                continue;
            };
            let rest: Vec<&str> = parts.collect();
            if rest.is_empty() {
                continue;
            }
            if key.eq_ignore_ascii_case("Host") {
                if let Some(prev) = current.take() {
                    out.push(prev);
                }
                let name = rest[0];
                if name.contains('*') || name.contains('?') {
                    continue;
                }
                let lower = name.to_ascii_lowercase();
                let prod_danger = lower.contains("prod") || lower.contains("prd");
                current = Some(HostEntry {
                    name: name.to_string(),
                    address: name.to_string(),
                    port: 22,
                    user: default_ssh_user(),
                    group: if prod_danger {
                        "production".into()
                    } else {
                        "imported".into()
                    },
                    tags: Vec::new(),
                    identity_file: None,
                    jump_host: None,
                    prod_danger,
                    keepalive_secs: 30,
                    dynamic_socks_port: None,
                    local_forwards: Vec::new(),
                });
            } else if let Some(entry) = &mut current {
                match key.to_ascii_lowercase().as_str() {
                    "hostname" => entry.address = rest[0].to_string(),
                    "user" => entry.user = rest[0].to_string(),
                    "port" => {
                        if let Ok(p) = rest[0].parse::<u16>() {
                            entry.port = p;
                        }
                    }
                    "identityfile" => entry.identity_file = Some(PathBuf::from(rest[0])),
                    "proxyjump" => entry.jump_host = Some(rest[0].to_string()),
                    _ => {}
                }
            }
        }
        if let Some(last) = current {
            out.push(last);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_openssh_config_and_flags_prod_hosts() {
        let cfg = "\
Host *\n  ServerAliveInterval 60\n
Host prod-db-01\n  HostName 10.20.1.5\n  User deploy\n  Port 2222\n  ProxyJump bastion\n
Host dev-box\n  HostName 192.168.1.20\n  User alice\n";
        let hosts = HostCatalog::import_openssh_config(cfg);
        assert_eq!(hosts.len(), 2);
        assert!(hosts[0].prod_danger);
        assert_eq!(hosts[0].port, 2222);
        assert_eq!(hosts[0].jump_host.as_deref(), Some("bastion"));
        assert!(!hosts[1].prod_danger);

        let cat = HostCatalog { hosts };
        // Excluding danger skips prod-db-01
        assert!(cat.select_by_tag("production", false).is_empty());
        assert_eq!(cat.select_by_tag("production", true).len(), 1);
    }
}
