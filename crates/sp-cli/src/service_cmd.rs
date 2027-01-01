//! `sp service` — Zero-bug Debian boot autostart management (modeled on `th service`).

use std::process::Command;

use anstream::println;
use anyhow::{bail, Context, Result};
use clap::{Subcommand, ValueEnum};
use owo_colors::OwoColorize;
use sp_core::paths::AppPaths;
use sp_core::service::{self, AutostartMode, UNIT_NAME};

use crate::daemon::{self, UpOpts};

#[derive(ValueEnum, Debug, Clone, Copy)]
pub enum ModeArg {
    /// Install XDG Panel-phase autostart + systemd graphical-session unit (Recommended).
    Auto,
    /// Only install `~/.config/autostart/smooth-panel.desktop`.
    Xdg,
    /// Only install `~/.config/systemd/user/smooth-panel.service`.
    Systemd,
}

impl From<ModeArg> for AutostartMode {
    fn from(m: ModeArg) -> Self {
        match m {
            ModeArg::Auto => AutostartMode::Auto,
            ModeArg::Xdg => AutostartMode::Xdg,
            ModeArg::Systemd => AutostartMode::Systemd,
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum ServiceCmd {
    /// Enable boot autostart on Debian (idempotent, race-free, duplicate-proof).
    Install {
        #[arg(long, value_enum, default_value_t = ModeArg::Auto)]
        mode: ModeArg,
    },
    /// Disable and remove boot autostart files.
    Uninstall,
    /// Start the taskbar service now.
    Start,
    /// Stop the taskbar service cleanly.
    Stop,
    /// Restart the taskbar service.
    Restart,
    /// Show boot autostart & systemd status.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Read panel and supervisor logs (`-f` to follow).
    Logs {
        #[arg(short, long)]
        follow: bool,
    },
}

pub fn run(cmd: ServiceCmd) -> Result<()> {
    let paths = AppPaths::discover()?;

    match cmd {
        ServiceCmd::Install { mode } => {
            let exe = std::env::current_exe().context("resolving smooth-panel executable")?;
            let report = service::install(&paths, &exe, mode.into())?;

            println!();
            if let Some(p) = &report.installed_xdg {
                println!(
                    "  {} Installed XDG Panel-phase autostart: {}",
                    "✓".green().bold(),
                    p.display().to_string().dimmed()
                );
            }
            if let Some(p) = &report.installed_systemd {
                let state = if report.systemd_enabled {
                    "enabled for graphical-session.target".green().to_string()
                } else {
                    "written (enable when systemd --user is active)".yellow().to_string()
                };
                println!(
                    "  {} Installed systemd user unit: {} ({state})",
                    "✓".green().bold(),
                    p.display().to_string().dimmed()
                );
            }
            for note in &report.notes {
                println!("  {} {}", "ℹ".cyan(), note.dimmed());
            }
            println!(
                "  {} Protected by kernel `flock` + `--wait-display` (no login race, no duplicates).",
                "→".dimmed()
            );
            println!(
                "  {} Run {} to verify everything.\n",
                "→".dimmed(),
                "sp doctor".cyan()
            );
            Ok(())
        }
        ServiceCmd::Uninstall => {
            let removed = service::uninstall(&paths)?;
            println!();
            if removed.is_empty() {
                println!("  {} No autostart entries were installed.\n", "ℹ".cyan());
            } else {
                for item in removed {
                    println!("  {} {item}", "✓".green().bold());
                }
                println!();
            }
            Ok(())
        }
        ServiceCmd::Start => {
            let status = service::inspect(&paths);
            if status.systemd_available
                && status.systemd_unit_installed
                && service::run_systemctl(&["--user", "start", UNIT_NAME]).is_ok()
            {
                println!("\n  {} Started {UNIT_NAME}.\n", "✓".green().bold());
                return Ok(());
            }
            daemon::cmd_up(UpOpts {
                foreground: false,
                wait_display: true,
                no_supervisor: false,
                dump_png: None,
                exit_after_ms: None,
            })
        }
        ServiceCmd::Stop => {
            let status = service::inspect(&paths);
            if status.systemd_available && status.systemd_active {
                let _ = service::run_systemctl(&["--user", "stop", UNIT_NAME]);
            }
            daemon::cmd_down()
        }
        ServiceCmd::Restart => {
            let status = service::inspect(&paths);
            if status.systemd_available
                && status.systemd_active
                && service::run_systemctl(&["--user", "restart", UNIT_NAME]).is_ok()
            {
                println!("\n  {} Restarted {UNIT_NAME}.\n", "✓".green().bold());
                return Ok(());
            }
            daemon::cmd_restart()
        }
        ServiceCmd::Status { json } => {
            let status = service::inspect(&paths);
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
                return Ok(());
            }
            println!();
            println!(
                "  {} XDG Autostart:  {} {}",
                if status.xdg_autostart_installed && status.xdg_exec_valid {
                    "✓".green().bold().to_string()
                } else {
                    "✗".yellow().bold().to_string()
                },
                if status.xdg_autostart_installed {
                    if status.xdg_exec_valid {
                        "installed & valid".green().to_string()
                    } else {
                        "installed (stale binary path! run `sp service install`)".red().to_string()
                    }
                } else {
                    "not installed".dimmed().to_string()
                },
                format!("({})", status.xdg_autostart_path.display()).dimmed()
            );
            println!(
                "  {} Systemd User:   {} {}",
                if status.systemd_enabled {
                    "✓".green().bold().to_string()
                } else {
                    "ℹ".cyan().to_string()
                },
                if !status.systemd_unit_installed {
                    "not installed".dimmed().to_string()
                } else if status.systemd_active {
                    "enabled & active".green().to_string()
                } else if status.systemd_enabled {
                    "enabled (graphical-session.target)".green().to_string()
                } else {
                    "unit present (not enabled)".yellow().to_string()
                },
                format!("({})", status.systemd_unit_path.display()).dimmed()
            );
            println!();
            Ok(())
        }
        ServiceCmd::Logs { follow } => {
            let sup = paths.supervisor_log();
            let panel = paths.panel_log();
            let mut files = Vec::new();
            if sup.is_file() {
                files.push(sup);
            }
            if panel.is_file() {
                files.push(panel);
            }
            if files.is_empty() {
                println!(
                    "\n  {} No logs yet under {} — start the panel with `sp up`.\n",
                    "ℹ".cyan(),
                    paths.logs_dir().display().to_string().dimmed()
                );
                return Ok(());
            }
            let mut args: Vec<String> = Vec::new();
            if follow {
                args.push("-F".to_string());
            } else {
                args.push("-n".to_string());
                args.push("120".to_string());
            }
            args.extend(files.iter().map(|p| p.display().to_string()));
            let st = Command::new("tail")
                .args(&args)
                .status()
                .context("spawning `tail` to read logs")?;
            if !st.success() {
                bail!("tail exited {st}");
            }
            Ok(())
        }
    }
}
