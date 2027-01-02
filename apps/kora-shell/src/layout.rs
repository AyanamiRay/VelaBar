//! Flat `SlotMap` split-pane layout tree, 32px CSD tabs, Presentation Mode masking,
//! Read-Only pane locks, Output & Stall Watcher, and `sessions.toml` snapshots.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use slotmap::{new_key_type, SlotMap};

new_key_type! {
    pub struct PaneKey;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitAxis {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneMeta {
    pub id: String,
    pub title: String,
    pub cwd: String,
    pub ssh_host: Option<String>,
    pub prod_danger: bool,
    pub read_only: bool,
    pub stall_timeout_secs: Option<u64>,
}

impl PaneMeta {
    /// Display title respecting Presentation Mode (`Ctrl+Shift+M`), hiding sensitive hostnames/IPs.
    #[must_use]
    pub fn display_title(&self, presentation_mode: bool) -> String {
        if presentation_mode {
            if self.ssh_host.is_some() {
                return format!("ssh://[redacted] ({})", self.id);
            }
            return format!("shell ({})", self.id);
        }
        if let Some(host) = &self.ssh_host {
            format!("{} — {}", host, self.title)
        } else {
            self.title.clone()
        }
    }
}

#[derive(Debug, Clone)]
pub enum SplitNode {
    Leaf(PaneKey),
    Branch {
        axis: SplitAxis,
        ratio_pct: u8,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

/// Flat `SlotMap`-indexed tab containing a binary split tree of terminal panes.
#[derive(Debug)]
pub struct ShellTab {
    pub name: String,
    pub panes: SlotMap<PaneKey, PaneMeta>,
    pub root: SplitNode,
    pub focused: PaneKey,
}

impl ShellTab {
    #[must_use]
    pub fn new(name: impl Into<String>, initial: PaneMeta) -> Self {
        let mut panes = SlotMap::with_key();
        let key = panes.insert(initial);
        Self {
            name: name.into(),
            panes,
            root: SplitNode::Leaf(key),
            focused: key,
        }
    }

    /// Split the currently focused pane along `axis` and focus the new sibling pane.
    pub fn split_focused(&mut self, axis: SplitAxis, new_pane: PaneMeta) -> PaneKey {
        let new_key = self.panes.insert(new_pane);
        let target = self.focused;
        Self::replace_leaf(&mut self.root, target, axis, new_key);
        self.focused = new_key;
        new_key
    }

    fn replace_leaf(node: &mut SplitNode, target: PaneKey, axis: SplitAxis, sibling: PaneKey) -> bool {
        match node {
            SplitNode::Leaf(k) if *k == target => {
                *node = SplitNode::Branch {
                    axis,
                    ratio_pct: 50,
                    first: Box::new(SplitNode::Leaf(target)),
                    second: Box::new(SplitNode::Leaf(sibling)),
                };
                true
            }
            SplitNode::Leaf(_) => false,
            SplitNode::Branch { first, second, .. } => {
                Self::replace_leaf(first, target, axis, sibling)
                    || Self::replace_leaf(second, target, axis, sibling)
            }
        }
    }

    #[must_use]
    pub fn pane_count(&self) -> usize {
        self.panes.len()
    }
}

/// Serializable `sessions.toml` workspace snapshot (never stores secrets or scrollback!).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionStore {
    #[serde(default)]
    pub sessions: Vec<SavedSession>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSession {
    pub name: String,
    pub panes: Vec<PaneMeta>,
}

impl SessionStore {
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

/// Output & Stall Watcher detecting silent hung builds/migrations.
#[derive(Debug, Clone)]
pub struct StallWatcher {
    threshold: Duration,
    last_output: Instant,
    notified: bool,
}

impl StallWatcher {
    #[must_use]
    pub fn new(threshold_secs: u64, now: Instant) -> Self {
        Self {
            threshold: Duration::from_secs(threshold_secs.max(5)),
            last_output: now,
            notified: false,
        }
    }

    pub fn record_output(&mut self, now: Instant) {
        self.last_output = now;
        self.notified = false;
    }

    #[must_use]
    pub fn check_stalled(&mut self, now: Instant) -> bool {
        if !self.notified && now.saturating_duration_since(self.last_output) >= self.threshold {
            self.notified = true;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slotmap_split_tree_and_presentation_mode_work() {
        let p1 = PaneMeta {
            id: "p1".into(),
            title: "bash".into(),
            cwd: "/home/dev".into(),
            ssh_host: Some("prod-api-01.internal".into()),
            prod_danger: true,
            read_only: false,
            stall_timeout_secs: Some(30),
        };
        assert_eq!(p1.display_title(false), "prod-api-01.internal — bash");
        assert_eq!(p1.display_title(true), "ssh://[redacted] (p1)");

        let mut tab = ShellTab::new("main", p1);
        let p2 = PaneMeta {
            id: "p2".into(),
            title: "logs".into(),
            cwd: "/var/log".into(),
            ssh_host: None,
            prod_danger: false,
            read_only: true,
            stall_timeout_secs: None,
        };
        tab.split_focused(SplitAxis::Horizontal, p2);
        assert_eq!(tab.pane_count(), 2);
    }
}
