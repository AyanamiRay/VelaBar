//! User-defined custom script widgets (`~/.config/smooth-panel/widgets.toml`).
//!
//! Runs shell commands on a background thread at configurable intervals, never
//! blocking the X11 UI thread, with click / right-click actions and hover tooltips.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const MAX_OUTPUT_CHARS: usize = 42;
const MAX_TOOLTIP_CHARS: usize = 120;

/// Definition of one user-configured custom script widget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomWidgetDef {
    /// Unique identifier (referenced as `custom:<name>` or included by `custom` module).
    pub name: String,
    /// Shell command executed via `sh -c` whose first stdout line is shown in the pill.
    pub command: String,
    /// Refresh interval in seconds (clamped to `2..=86400`, default `30`).
    #[serde(default = "default_interval")]
    pub interval_secs: u64,
    /// Optional prefix string (e.g. `"GPU "` or `"☀ "`).
    #[serde(default)]
    pub prefix: String,
    /// Optional shell command run on left click.
    #[serde(default)]
    pub on_click: Option<String>,
    /// Optional shell command run on right click.
    #[serde(default)]
    pub on_right_click: Option<String>,
    /// Optional static tooltip or shell command (`cmd:...`) for hover preview.
    #[serde(default)]
    pub tooltip: Option<String>,
}

fn default_interval() -> u64 {
    30
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WidgetsFile {
    #[serde(default)]
    pub widget: Vec<CustomWidgetDef>,
}

/// Live rendered state of one custom widget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomWidgetState {
    pub name: String,
    pub text: String,
    pub tooltip: String,
}

/// Load custom widget definitions from `~/.config/smooth-panel/widgets.toml`.
/// Returns an empty list if the file does not exist or fails to parse.
#[must_use]
pub fn load_widgets(path: &Path) -> Vec<CustomWidgetDef> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    toml::from_str::<WidgetsFile>(&raw)
        .map(|wf| {
            wf.widget
                .into_iter()
                .filter(|w| !w.name.trim().is_empty() && !w.command.trim().is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Atomically persist custom widget definitions to `widgets.toml`.
pub fn save_widgets(path: &Path, widgets: &[CustomWidgetDef]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let header = "# smooth-panel custom script widgets — edit directly or via `sp widget add`\n\n";
    let body = toml::to_string_pretty(&WidgetsFile {
        widget: widgets.to_vec(),
    })
    .context("serializing widgets.toml")?;
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, format!("{header}{body}"))
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

enum WidgetCmd {
    Reload(Vec<CustomWidgetDef>),
    Click { name: String, right: bool },
    Stop,
}

/// Asynchronous background runner for user custom script widgets.
pub struct CustomWidgetWorker {
    latest: Arc<Mutex<Vec<CustomWidgetState>>>,
    generation: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    tx: Option<mpsc::Sender<WidgetCmd>>,
}

impl CustomWidgetWorker {
    /// Start the worker. If `initial` is empty, does NOT spawn a thread until `reload` provides widgets.
    #[must_use]
    pub fn start(initial: Vec<CustomWidgetDef>) -> Self {
        let latest = Arc::new(Mutex::new(Vec::new()));
        let generation = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let mut worker = Self {
            latest,
            generation,
            stop,
            tx: None,
        };
        if !initial.is_empty() {
            worker.spawn_thread(initial);
        }
        worker
    }

    fn spawn_thread(&mut self, initial: Vec<CustomWidgetDef>) {
        let (tx, rx) = mpsc::channel::<WidgetCmd>();
        let latest_bg = Arc::clone(&self.latest);
        let gen_bg = Arc::clone(&self.generation);
        let stop_bg = Arc::clone(&self.stop);

        let _ = std::thread::Builder::new()
            .name("sp-widgets".into())
            .spawn(move || {
                let mut defs = initial;
                let mut last_run: Vec<Option<Instant>> = vec![None; defs.len()];
                let mut states: Vec<CustomWidgetState> = defs
                    .iter()
                    .map(|d| CustomWidgetState {
                        name: d.name.clone(),
                        text: format!("{}…", d.prefix),
                        tooltip: d.tooltip.clone().unwrap_or_else(|| d.name.clone()),
                    })
                    .collect();

                while !stop_bg.load(Ordering::Relaxed) {
                    let mut changed = false;
                    let now = Instant::now();
                    for (i, def) in defs.iter().enumerate() {
                        let interval = Duration::from_secs(def.interval_secs.clamp(2, 86_400));
                        let due = last_run
                            .get(i)
                            .and_then(|t| *t)
                            .is_none_or(|t| now.duration_since(t) >= interval);
                        if !due {
                            continue;
                        }
                        if let Some(slot) = last_run.get_mut(i) {
                            *slot = Some(Instant::now());
                        }
                        if let Some(out) = run_shell_capture(&def.command, MAX_OUTPUT_CHARS) {
                            let text = format!("{}{}", def.prefix, out);
                            let tooltip = match def.tooltip.as_deref() {
                                Some(t) if t.starts_with("cmd:") => {
                                    run_shell_capture(&t[4..], MAX_TOOLTIP_CHARS)
                                        .unwrap_or_else(|| text.clone())
                                }
                                Some(t) if !t.is_empty() => t.to_string(),
                                _ => format!("{} — {}", def.name, text),
                            };
                            if let Some(st) = states.get_mut(i) {
                                if st.text != text || st.tooltip != tooltip {
                                    st.text = text;
                                    st.tooltip = tooltip;
                                    changed = true;
                                }
                            }
                        }
                    }
                    if changed {
                        if let Ok(mut g) = latest_bg.lock() {
                            *g = states.clone();
                        }
                        gen_bg.fetch_add(1, Ordering::Release);
                    }

                    match rx.recv_timeout(Duration::from_millis(500)) {
                        Ok(WidgetCmd::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Ok(WidgetCmd::Reload(new_defs)) => {
                            defs = new_defs;
                            last_run = vec![None; defs.len()];
                            states = defs
                                .iter()
                                .map(|d| CustomWidgetState {
                                    name: d.name.clone(),
                                    text: format!("{}…", d.prefix),
                                    tooltip: d.tooltip.clone().unwrap_or_else(|| d.name.clone()),
                                })
                                .collect();
                            if let Ok(mut g) = latest_bg.lock() {
                                *g = states.clone();
                            }
                            gen_bg.fetch_add(1, Ordering::Release);
                        }
                        Ok(WidgetCmd::Click { name, right }) => {
                            if let Some((idx, def)) =
                                defs.iter().enumerate().find(|(_, d)| d.name == name)
                            {
                                let cmd = if right {
                                    def.on_right_click.as_deref()
                                } else {
                                    def.on_click.as_deref()
                                };
                                if let Some(c) = cmd.filter(|s| !s.trim().is_empty()) {
                                    spawn_shell_detached(c);
                                    // Trigger quick refresh after user click
                                    if let Some(slot) = last_run.get_mut(idx) {
                                        *slot = None;
                                    }
                                }
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
            });

        self.tx = Some(tx);
    }

    pub fn reload(&mut self, defs: Vec<CustomWidgetDef>) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(WidgetCmd::Reload(defs));
        } else if !defs.is_empty() {
            self.spawn_thread(defs);
        }
    }

    pub fn click(&self, name: &str, right: bool) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(WidgetCmd::Click {
                name: name.to_string(),
                right,
            });
        }
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn states(&self) -> Vec<CustomWidgetState> {
        self.latest.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(tx) = &self.tx {
            let _ = tx.send(WidgetCmd::Stop);
        }
    }
}

impl Drop for CustomWidgetWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_shell_capture(cmd: &str, max_chars: usize) -> Option<String> {
    let out = Command::new("sh")
        .args(["-c", cmd])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let first_line = text.lines().find(|l| !l.trim().is_empty())?.trim();
    let truncated: String = first_line.chars().take(max_chars).collect();
    Some(truncated)
}

fn spawn_shell_detached(cmd: &str) {
    let _ = Command::new("sh")
        .args(["-c", cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_widgets_toml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("widgets.toml");
        let defs = vec![CustomWidgetDef {
            name: "gpu".into(),
            command: "echo 42C".into(),
            interval_secs: 5,
            prefix: "GPU ".into(),
            on_click: Some("xterm".into()),
            on_right_click: None,
            tooltip: Some("GPU Temperature".into()),
        }];
        save_widgets(&path, &defs).unwrap();
        let loaded = load_widgets(&path);
        assert_eq!(loaded, defs);
    }
}
