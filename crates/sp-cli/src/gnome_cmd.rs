//! `sp gnome` — Reversible, zero-sudo Debian `gnome-panel` replacement and restoration.

use anstream::println;
use anyhow::Result;
use clap::Subcommand;
use owo_colors::OwoColorize;
use sp_core::gnome;
use sp_core::paths::AppPaths;
use sp_core::service::{self, AutostartMode};
use sp_panel::x11_env;

use crate::daemon::{self, UpOpts};

#[derive(Subcommand, Debug)]
pub enum GnomeCmd {
    /// Inspect whether `gnome-panel` is installed, running, or safely disabled.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Safely disable `gnome-panel` at the user level (reversible!), enable autostart, and launch `smooth-panel`.
    Replace {
        /// Skip automatically enabling boot autostart (`sp service install`).
        #[arg(long)]
        no_autostart: bool,
        /// Skip launching `smooth-panel` immediately (useful in headless setup scripts).
        #[arg(long)]
        no_start: bool,
    },
    /// Undo `sp gnome replace` and restore Debian's original `gnome-panel`.
    Restore,
}

pub fn run(cmd: GnomeCmd) -> Result<()> {
    let paths = AppPaths::discover()?;

    match cmd {
        GnomeCmd::Status { json } => {
            let st = gnome::inspect(&paths);
            if json {
                println!("{}", serde_json::to_string_pretty(&st)?);
                return Ok(());
            }
            println!();
            println!(
                "  {} gnome-panel installed: {}",
                if st.installed {
                    "ℹ".cyan().to_string()
                } else {
                    "✓".green().to_string()
                },
                if st.installed { "yes" } else { "no" }
            );
            println!(
                "  {} running pids:          {}",
                if st.running_pids.is_empty() {
                    "✓".green().to_string()
                } else {
                    "!".yellow().bold().to_string()
                },
                if st.running_pids.is_empty() {
                    "none".green().to_string()
                } else {
                    format!("{:?}", st.running_pids).yellow().to_string()
                }
            );
            println!(
                "  {} autostart shadowed:    {}",
                if st.autostart_shadowed {
                    "✓".green().to_string()
                } else {
                    "·".dimmed().to_string()
                },
                st.autostart_shadowed
            );
            println!(
                "  {} systemd unit masked:   {}",
                if st.systemd_masked {
                    "✓".green().to_string()
                } else {
                    "·".dimmed().to_string()
                },
                st.systemd_masked
            );
            println!(
                "  {} session:               {} / {}",
                "ℹ".cyan(),
                if st.session_desktop.is_empty() { "unknown" } else { &st.session_desktop },
                if st.session_type.is_empty() { "unknown" } else { &st.session_type }
            );
            if st.installed && !st.is_replaced() {
                println!(
                    "\n  {} Run {} to switch cleanly to smooth-panel.\n",
                    "→".dimmed(),
                    "sp gnome replace".cyan()
                );
            } else {
                println!();
            }
            Ok(())
        }
        GnomeCmd::Replace {
            no_autostart,
            no_start,
        } => {
            let report = gnome::replace(&paths)?;
            println!();
            for act in &report.actions {
                println!("  {} {act}", "✓".green().bold());
            }

            if !no_autostart {
                if let Ok(exe) = std::env::current_exe() {
                    let _ = service::install(&paths, &exe, AutostartMode::Auto)?;
                    println!(
                        "  {} Enabled boot autostart (XDG Panel-phase + systemd user unit)",
                        "✓".green().bold()
                    );
                }
            }

            if !no_start && x11_env::is_display_reachable() {
                daemon::cmd_up(UpOpts {
                    foreground: false,
                    wait_display: false,
                    no_supervisor: false,
                    dump_png: None,
                    exit_after_ms: None,
                })?;
            } else if !no_start {
                println!(
                    "  {} No active X11 display in this shell — smooth-panel will start automatically on your next desktop login.",
                    "ℹ".cyan()
                );
            }

            println!(
                "  {} You can revert anytime with: {}\n",
                "→".dimmed(),
                "sp gnome restore".cyan()
            );
            Ok(())
        }
        GnomeCmd::Restore => {
            let actions = gnome::restore(&paths)?;
            println!();
            for act in actions {
                println!("  {} {act}", "✓".green().bold());
            }
            println!(
                "  {} Log out and back in (or run `gnome-panel &`) to use gnome-panel again.\n",
                "→".dimmed()
            );
            Ok(())
        }
    }
}
