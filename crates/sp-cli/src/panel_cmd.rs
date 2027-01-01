//! Live taskbar control commands: `reload`, `launcher`, `windows`, `focus`, `close`,
//! `workspace`, and `pin`.

use std::time::Duration;

use anstream::println;
use anyhow::{bail, Context, Result};
use clap::Subcommand;
use owo_colors::OwoColorize;
use sp_core::ipc::{self, IpcRequest, IpcResponse, WindowSummary};
use sp_core::paths::AppPaths;
use sp_core::settings::{self, Resolver, SettingsFile, TypedValue};

use crate::settings_cmd;

#[derive(Subcommand, Debug)]
pub enum PinCmd {
    /// List currently pinned quick-launch apps.
    #[command(visible_alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// Pin an application (`.desktop` ID or executable name) to the taskbar.
    Add { app: String },
    /// Remove a pinned application from the taskbar.
    #[command(visible_alias = "remove")]
    Rm { app: String },
}

pub fn cmd_reload() -> Result<()> {
    let resp = send(IpcRequest::Reload)?;
    match resp {
        IpcResponse::Ok { message } => {
            println!("\n  {} {message}\n", "✓".green().bold());
            Ok(())
        }
        IpcResponse::Error { message } => bail!("{message}"),
        _ => Ok(()),
    }
}

pub fn cmd_launcher() -> Result<()> {
    let _ = send(IpcRequest::ToggleLauncher)?;
    Ok(())
}

pub fn cmd_windows(json: bool) -> Result<()> {
    let resp = send(IpcRequest::ListWindows)?;
    let IpcResponse::Windows { windows } = resp else {
        bail!("unexpected reply: {resp:?}");
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&windows)?);
        return Ok(());
    }
    println!();
    if windows.is_empty() {
        println!("  {} No managed windows currently open.\n", "ℹ".cyan());
        return Ok(());
    }
    for w in &windows {
        let mark = if w.active {
            "●".cyan().bold().to_string()
        } else if w.minimized {
            "◌".dimmed().to_string()
        } else {
            "○".dimmed().to_string()
        };
        let ws = if w.desktop < 0 {
            "all".to_string()
        } else {
            format!("ws{}", w.desktop + 1)
        };
        println!(
            "  {mark} {:<10} {:<4} {:<16} {}",
            format!("0x{:x}", w.id).dimmed(),
            ws.dimmed(),
            w.app_class.cyan(),
            w.title
        );
    }
    println!();
    Ok(())
}

pub fn cmd_focus(query: &str) -> Result<()> {
    let target = resolve_window_query(query)?;
    let _ = send(IpcRequest::FocusWindow { id: target.id })?;
    println!(
        "\n  {} Focused {} ({})\n",
        "✓".green().bold(),
        target.title.bold(),
        format!("0x{:x}", target.id).dimmed()
    );
    Ok(())
}

pub fn cmd_close(query: &str) -> Result<()> {
    let target = resolve_window_query(query)?;
    let _ = send(IpcRequest::CloseWindow { id: target.id })?;
    println!(
        "\n  {} Sent close request to {} ({})\n",
        "✓".green().bold(),
        target.title.bold(),
        format!("0x{:x}", target.id).dimmed()
    );
    Ok(())
}

pub fn cmd_workspace(number: u32) -> Result<()> {
    if number == 0 {
        bail!("workspace number is 1-based (pass 1, 2, 3, …)");
    }
    let _ = send(IpcRequest::SwitchWorkspace { index: number - 1 })?;
    println!("\n  {} Switched to workspace {number}.\n", "✓".green().bold());
    Ok(())
}

pub fn cmd_pin(cmd: PinCmd) -> Result<()> {
    let def = settings::require_def("pinned.apps")?;
    let resolver = Resolver::from_process()?;
    let mut current: Vec<String> = resolver
        .resolve("pinned.apps")?
        .value
        .as_list()
        .map(|s| s.to_vec())
        .unwrap_or_default();

    match cmd {
        PinCmd::List { json } => {
            if json {
                println!("{}", serde_json::to_string_pretty(&current)?);
                return Ok(());
            }
            println!();
            if current.is_empty() {
                println!("  {} No pinned apps. Add one with `sp pin add <app>`.\n", "ℹ".cyan());
            } else {
                for (i, app) in current.iter().enumerate() {
                    println!("  {}. {}", (i + 1).to_string().dimmed(), app.cyan());
                }
                println!();
            }
            Ok(())
        }
        PinCmd::Add { app } => {
            let trimmed = app.trim().trim_end_matches(".desktop").to_string();
            if trimmed.is_empty() {
                bail!("application name cannot be empty");
            }
            if !current.iter().any(|a| a.eq_ignore_ascii_case(&trimmed)) {
                current.push(trimmed.clone());
                let mut file = SettingsFile::load_default()?;
                file.set(def, TypedValue::List(current));
                file.save()?;
                let _ = settings_cmd::try_hot_reload();
                println!("\n  {} Pinned `{}` to the taskbar.\n", "✓".green().bold(), trimmed.cyan());
            } else {
                println!("\n  {} `{}` is already pinned.\n", "ℹ".cyan(), trimmed);
            }
            Ok(())
        }
        PinCmd::Rm { app } => {
            let trimmed = app.trim().trim_end_matches(".desktop");
            let before = current.len();
            current.retain(|a| !a.eq_ignore_ascii_case(trimmed));
            if current.len() == before {
                println!("\n  {} `{trimmed}` was not pinned.\n", "ℹ".cyan());
                return Ok(());
            }
            let mut file = SettingsFile::load_default()?;
            file.set(def, TypedValue::List(current));
            file.save()?;
            let _ = settings_cmd::try_hot_reload();
            println!("\n  {} Unpinned `{trimmed}`.\n", "✓".green().bold());
            Ok(())
        }
    }
}

fn send(req: IpcRequest) -> Result<IpcResponse> {
    let paths = AppPaths::discover()?;
    ipc::send_request(&paths.socket_path(), &req, Duration::from_secs(2))
        .with_context(|| "smooth-panel is not running — start it with `sp up`")
}

fn resolve_window_query(query: &str) -> Result<WindowSummary> {
    let IpcResponse::Windows { windows } = send(IpcRequest::ListWindows)? else {
        bail!("failed to query open windows");
    };
    let q = query.trim();
    if let Some(hex) = q.strip_prefix("0x").or_else(|| q.strip_prefix("0X")) {
        if let Ok(id) = u32::from_str_radix(hex, 16) {
            if let Some(w) = windows.into_iter().find(|w| w.id == id) {
                return Ok(w);
            }
            bail!("no open window with id 0x{id:x}");
        }
    }
    if let Ok(id) = q.parse::<u32>() {
        if let Some(w) = windows.iter().find(|w| w.id == id) {
            return Ok(w.clone());
        }
    }
    let lower = q.to_ascii_lowercase();
    windows
        .into_iter()
        .find(|w| {
            w.title.to_ascii_lowercase().contains(&lower)
                || w.app_class.to_ascii_lowercase().contains(&lower)
        })
        .with_context(|| format!("no open window matching `{q}` (run `sp windows` to list them)"))
}
