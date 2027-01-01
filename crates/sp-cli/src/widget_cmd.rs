//! User custom script widgets management (`sp widget`).

use std::time::Duration;

use anstream::println;
use anyhow::{bail, Result};
use clap::Subcommand;
use owo_colors::OwoColorize;
use sp_core::ipc::{self, IpcRequest};
use sp_core::paths::AppPaths;
use sp_core::widgets::{self, CustomWidgetDef};

#[derive(Subcommand, Debug)]
pub enum WidgetCmd {
    /// List configured custom script widgets.
    #[command(alias = "ls")]
    List,
    /// Add or update a custom shell-command widget pill on the taskbar.
    Add {
        /// Unique widget name (e.g. `weather`, `gpu`, `smooth`).
        name: String,
        /// Shell command whose first output line is displayed on the bar.
        command: String,
        /// Refresh interval in seconds (default 30).
        #[arg(long, default_value_t = 30)]
        interval: u64,
        /// Optional prefix text (e.g. `"GPU "`).
        #[arg(long, default_value = "")]
        prefix: String,
        /// Optional shell command run when left-clicking the widget.
        #[arg(long)]
        click: Option<String>,
        /// Optional static tooltip or `cmd:<command>` for hover preview.
        #[arg(long)]
        tooltip: Option<String>,
    },
    /// Remove a custom widget by name.
    #[command(alias = "remove")]
    Rm { name: String },
}

pub fn run(cmd: WidgetCmd) -> Result<()> {
    let paths = AppPaths::discover()?;
    let file = paths.widgets_file();

    match cmd {
        WidgetCmd::List => {
            let list = widgets::load_widgets(&file);
            println!();
            if list.is_empty() {
                println!("  {}", "No custom widgets configured yet.".dimmed());
                println!(
                    "  Example: {}",
                    "sp widget add weather \"curl -s 'wttr.in?format=%t'\" --interval 600".cyan()
                );
            } else {
                println!("  {}", "Custom script widgets".bold());
                for w in &list {
                    println!(
                        "    {} {:<14} every {:>3}s  {}",
                        "•".cyan(),
                        w.name.cyan().bold(),
                        w.interval_secs,
                        w.command.dimmed()
                    );
                }
            }
            println!();
            println!("  {} {}", "Widgets file:".dimmed(), file.display());
            println!();
        }
        WidgetCmd::Add {
            name,
            command,
            interval,
            prefix,
            click,
            tooltip,
        } => {
            let mut list = widgets::load_widgets(&file);
            let def = CustomWidgetDef {
                name: name.clone(),
                command,
                interval_secs: interval.clamp(2, 86_400),
                prefix,
                on_click: click,
                on_right_click: None,
                tooltip,
            };
            if let Some(existing) = list.iter_mut().find(|w| w.name == name) {
                *existing = def;
            } else {
                list.push(def);
            }
            widgets::save_widgets(&file, &list)?;
            let reloaded = ipc::send_request(
                &paths.socket_path(),
                &IpcRequest::Reload,
                Duration::from_secs(2),
            )
            .is_ok();
            println!(
                "  {} Saved custom widget {}{}",
                "✓".green().bold(),
                name.cyan().bold(),
                if reloaded { " (live reloaded)" } else { "" }
            );
        }
        WidgetCmd::Rm { name } => {
            let mut list = widgets::load_widgets(&file);
            let before = list.len();
            list.retain(|w| w.name != name);
            if list.len() == before {
                bail!("custom widget `{name}` not found");
            }
            widgets::save_widgets(&file, &list)?;
            let reloaded = ipc::send_request(
                &paths.socket_path(),
                &IpcRequest::Reload,
                Duration::from_secs(2),
            )
            .is_ok();
            println!(
                "  {} Removed custom widget {}{}",
                "✓".green().bold(),
                name.cyan().bold(),
                if reloaded { " (live reloaded)" } else { "" }
            );
        }
    }
    Ok(())
}
