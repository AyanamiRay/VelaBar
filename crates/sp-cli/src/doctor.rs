//! `sp doctor` — Smooth-style comprehensive Debian desktop diagnostic & `--fix` auto-repair.

use std::process::{Command, Stdio};

use anstream::println;
use anyhow::Result;
use owo_colors::OwoColorize;
use serde::Serialize;
use sp_core::desktop_entry;
use sp_core::gnome;
use sp_core::health;
use sp_core::paths::AppPaths;
use sp_core::service::{self, AutostartMode};
use sp_core::settings::Resolver;
use sp_core::single_instance;
use sp_panel::x11_env;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
enum CheckLevel {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize)]
struct CheckResult {
    name: String,
    level: CheckLevel,
    detail: String,
    fix_hint: Option<String>,
    fixed: bool,
}

pub fn run(fix: bool, json: bool) -> Result<()> {
    let paths = AppPaths::discover()?;
    let mut checks = Vec::new();

    // 1. Display & session check
    let session_type = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let display_ok = x11_env::is_display_reachable();
    if display_ok {
        let disp = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
        let note = if session_type.eq_ignore_ascii_case("wayland") && desktop.contains("GNOME") {
            format!(
                "XWayland reachable ({disp}), but session is GNOME Wayland — GNOME Flashback / Xorg gives native EWMH struts"
            )
        } else {
            format!("X11 reachable ({disp}, desktop={desktop:?}, session={session_type:?})")
        };
        let level = if session_type.eq_ignore_ascii_case("wayland") && desktop.contains("GNOME") {
            CheckLevel::Warn
        } else {
            CheckLevel::Pass
        };
        checks.push(CheckResult {
            name: "X11 display session".into(),
            level,
            detail: note,
            fix_hint: None,
            fixed: false,
        });
    } else {
        checks.push(CheckResult {
            name: "X11 display session".into(),
            level: CheckLevel::Warn,
            detail: "No X11 display reachable in this shell (normal over SSH/TTY)".into(),
            fix_hint: Some("Run inside your Debian desktop session or verify `echo $DISPLAY`".into()),
            fixed: false,
        });
    }

    // 2. Stale IPC socket / lock check
    let sock = paths.socket_path();
    let h = health::probe(&sock);
    let locked = single_instance::is_locked(&paths.panel_lock_file()).is_some();
    if sock.exists() && !h.is_up() && !locked {
        let mut fixed = false;
        if fix && std::fs::remove_file(&sock).is_ok() {
            fixed = true;
        }
        checks.push(CheckResult {
            name: "Runtime IPC socket".into(),
            level: if fixed { CheckLevel::Pass } else { CheckLevel::Warn },
            detail: if fixed {
                format!("Removed stale socket {}", sock.display())
            } else {
                format!("Stale socket found at {}", sock.display())
            },
            fix_hint: (!fixed).then(|| "Run `sp doctor --fix` to remove stale socket".into()),
            fixed,
        });
    } else if let health::Health::Up { status } = &h {
        checks.push(CheckResult {
            name: "Panel health".into(),
            level: CheckLevel::Pass,
            detail: format!(
                "Healthy (pid {}, {}, {}, theme {})",
                status.pid, status.geometry, status.position, status.theme
            ),
            fix_hint: None,
            fixed: false,
        });
    } else {
        checks.push(CheckResult {
            name: "Panel health".into(),
            level: CheckLevel::Warn,
            detail: "Panel is not currently running".into(),
            fix_hint: Some("Start it with `sp up`".into()),
            fixed: false,
        });
    }

    // 3. gnome-panel conflict check
    let gp = gnome::inspect(&paths);
    if gp.installed && !gp.is_replaced() {
        let mut fixed = false;
        if fix && gnome::replace(&paths).is_ok() {
            fixed = true;
        }
        checks.push(CheckResult {
            name: "gnome-panel conflict".into(),
            level: if fixed { CheckLevel::Pass } else { CheckLevel::Warn },
            detail: if fixed {
                "Safely shadowed gnome-panel autostart & stopped active instance".into()
            } else if !gp.running_pids.is_empty() {
                format!("gnome-panel is currently running (pids {:?})", gp.running_pids)
            } else {
                "gnome-panel is installed and not shadowed (may respawn on login)".into()
            },
            fix_hint: (!fixed).then(|| "Run `sp gnome replace` (reversible via `sp gnome restore`)".into()),
            fixed,
        });
    } else {
        checks.push(CheckResult {
            name: "gnome-panel conflict".into(),
            level: CheckLevel::Pass,
            detail: if gp.installed {
                "gnome-panel is cleanly shadowed and stopped".into()
            } else {
                "gnome-panel not installed (no conflict)".into()
            },
            fix_hint: None,
            fixed: false,
        });
    }

    // 4. Boot autostart integrity check
    let svc = service::inspect(&paths);
    if svc.xdg_autostart_installed && svc.xdg_exec_valid {
        checks.push(CheckResult {
            name: "Boot autostart".into(),
            level: CheckLevel::Pass,
            detail: format!(
                "XDG Panel-phase valid{}",
                if svc.systemd_enabled {
                    " + systemd graphical-session enabled"
                } else {
                    ""
                }
            ),
            fix_hint: None,
            fixed: false,
        });
    } else {
        let mut fixed = false;
        if fix {
            if let Ok(exe) = std::env::current_exe() {
                if service::install(&paths, &exe, AutostartMode::Auto).is_ok() {
                    fixed = true;
                }
            }
        }
        checks.push(CheckResult {
            name: "Boot autostart".into(),
            level: if fixed { CheckLevel::Pass } else { CheckLevel::Warn },
            detail: if fixed {
                "Installed XDG Panel-phase autostart + systemd graphical-session unit".into()
            } else if svc.xdg_autostart_installed {
                "Autostart desktop file points to a missing binary path".into()
            } else {
                "Boot autostart is not installed yet".into()
            },
            fix_hint: (!fixed).then(|| "Run `sp service install`".into()),
            fixed,
        });
    }

    // 5. Settings TOML check
    let resolver = Resolver::from_process()?;
    if let Some(err) = &resolver.file.parse_error {
        checks.push(CheckResult {
            name: "Settings file".into(),
            level: CheckLevel::Fail,
            detail: format!("{} has error: {err}", resolver.file.path().display()),
            fix_hint: Some("Inspect or remove the malformed line in settings.toml".into()),
            fixed: false,
        });
    } else {
        checks.push(CheckResult {
            name: "Settings file".into(),
            level: CheckLevel::Pass,
            detail: format!("Valid ({})", resolver.file.path().display()),
            fix_hint: None,
            fixed: false,
        });
    }

    // 6. Desktop application index check
    let apps = desktop_entry::discover_apps();
    checks.push(CheckResult {
        name: "Application catalog".into(),
        level: if apps.is_empty() { CheckLevel::Warn } else { CheckLevel::Pass },
        detail: format!("Indexed {} desktop applications", apps.len()),
        fix_hint: apps
            .is_empty()
            .then(|| "Check `/usr/share/applications` for `.desktop` files".into()),
        fixed: false,
    });

    // 7. Audio & session helper availability
    let audio_tool = ["wpctl", "pactl", "amixer"]
        .into_iter()
        .find(|b| cmd_exists(b));
    checks.push(CheckResult {
        name: "Audio volume backend".into(),
        level: if audio_tool.is_some() { CheckLevel::Pass } else { CheckLevel::Warn },
        detail: match audio_tool {
            Some(tool) => format!("Detected `{tool}`"),
            None => "Neither `wpctl`, `pactl`, nor `amixer` found (volume applet auto-hidden)".into(),
        },
        fix_hint: audio_tool
            .is_none()
            .then(|| "Install `wireplumber` or `pulseaudio-utils` for volume control".into()),
        fixed: false,
    });

    if json {
        println!("{}", serde_json::to_string_pretty(&checks)?);
        return Ok(());
    }

    println!();
    println!("  {} {}", "✻".cyan().bold(), "smooth-panel doctor".bold());
    println!();
    let mut warnings = 0usize;
    let mut failures = 0usize;
    for c in &checks {
        let icon = match c.level {
            CheckLevel::Pass => "✓".green().bold().to_string(),
            CheckLevel::Warn => {
                warnings += 1;
                "!".yellow().bold().to_string()
            }
            CheckLevel::Fail => {
                failures += 1;
                "✗".red().bold().to_string()
            }
        };
        let suffix = if c.fixed {
            " [fixed]".green().to_string()
        } else {
            String::new()
        };
        println!("    {icon} {:<22} {}{suffix}", c.name.bold(), c.detail.dimmed());
        if let Some(hint) = &c.fix_hint {
            println!("      {} {}", "→".dimmed(), hint.cyan());
        }
    }
    println!();
    if failures == 0 && warnings == 0 {
        println!("  {} All checks passed.\n", "✓".green().bold());
    } else if !fix {
        println!(
            "  {} {warnings} warning(s), {failures} failure(s) — run {} to auto-fix.\n",
            "→".dimmed(),
            "sp doctor --fix".cyan()
        );
    } else {
        println!("  {} Completed with {warnings} warning(s), {failures} failure(s).\n", "→".dimmed());
    }
    Ok(())
}

fn cmd_exists(bin: &str) -> bool {
    Command::new("which")
        .arg(bin)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
