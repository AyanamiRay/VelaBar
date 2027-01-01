//! `sp settings` — Smooth-style typed settings CLI with automatic live hot-reload.

use std::time::Duration;

use anstream::println;
use anyhow::Result;
use clap::Subcommand;
use owo_colors::OwoColorize;
use sp_core::ipc::{self, IpcRequest};
use sp_core::paths::AppPaths;
use sp_core::settings::{self, Resolver, SettingsFile, Source};

#[derive(Subcommand, Debug)]
pub enum SettingsCmd {
    /// List every setting, its effective value, source, and default.
    #[command(visible_alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show one setting's effective value.
    #[command(visible_alias = "get")]
    Show {
        /// Dotted key, e.g. `panel.position` or `panel.theme`.
        key: String,
        #[arg(long)]
        json: bool,
    },
    /// Set a setting (validated and hot-reloaded into the running panel immediately).
    Set {
        /// Dotted key, e.g. `panel.position`.
        key: String,
        /// New value.
        value: String,
        #[arg(long)]
        json: bool,
    },
    /// Remove a setting from `settings.toml` so it returns to its default.
    Unset {
        key: String,
        #[arg(long)]
        json: bool,
    },
    /// Show full documentation, allowed values, env var, and reload behavior for one setting.
    Explain {
        key: String,
        #[arg(long)]
        json: bool,
    },
    /// Print the settings file path.
    Path {
        #[arg(long)]
        json: bool,
    },
}

pub fn run(cmd: SettingsCmd) -> Result<()> {
    match cmd {
        SettingsCmd::List { json } => {
            let resolver = Resolver::from_process()?;
            let all = resolver.resolve_all();
            if json {
                let arr: Vec<_> = all.iter().map(|r| r.to_json()).collect();
                println!("{}", serde_json::to_string_pretty(&arr)?);
                return Ok(());
            }
            println!();
            let key_w = all.iter().map(|r| r.def.key.len()).max().unwrap_or(20);
            for r in &all {
                let val_str = r.value.to_raw();
                let src_badge = match r.source {
                    Source::Env => "[env]".yellow().to_string(),
                    Source::File => "[file]".green().to_string(),
                    Source::Default => "[default]".dimmed().to_string(),
                };
                println!(
                    "  {:<width$}  {:<28}  {}",
                    r.def.key.cyan(),
                    val_str,
                    src_badge,
                    width = key_w
                );
            }
            if let Some(err) = &resolver.file.parse_error {
                println!("\n  {} settings.toml parse warning: {err}", "!".yellow().bold());
            }
            println!(
                "\n  {} {}\n",
                "File:".dimmed(),
                resolver.file.path().display().to_string().dimmed()
            );
            Ok(())
        }
        SettingsCmd::Show { key, json } => {
            let resolver = Resolver::from_process()?;
            let r = resolver.resolve(&key)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r.to_json())?);
            } else {
                println!("{}", r.value.to_raw());
            }
            Ok(())
        }
        SettingsCmd::Set { key, value, json } => {
            let def = settings::require_def(&key)?;
            let typed = settings::parse_value(def, &value)?;
            let mut file = SettingsFile::load_default()?;
            file.set(def, typed.clone());
            file.save()?;

            let reloaded = if def.hot_reload {
                try_hot_reload()
            } else {
                false
            };

            if json {
                let out = serde_json::json!({
                    "key": def.key,
                    "value": typed.to_json(),
                    "path": file.path(),
                    "hot_reloaded": reloaded,
                    "restart_required": !def.hot_reload,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!(
                    "\n  {} {} = {}  {}",
                    "✓".green().bold(),
                    def.key.bold(),
                    typed.to_raw().cyan(),
                    format!("({})", file.path().display()).dimmed()
                );
                if reloaded {
                    println!("  {} Applied live to running panel.", "→".dimmed());
                } else if !def.hot_reload {
                    println!(
                        "  {} Takes effect on next restart ({}).",
                        "→".dimmed(),
                        "sp restart".cyan()
                    );
                }
                println!();
            }
            Ok(())
        }
        SettingsCmd::Unset { key, json } => {
            let def = settings::require_def(&key)?;
            let mut file = SettingsFile::load_default()?;
            let removed = file.unset(def);
            if removed {
                file.save()?;
            }
            let reloaded = if removed && def.hot_reload {
                try_hot_reload()
            } else {
                false
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "key": def.key,
                        "removed": removed,
                        "default": def.default_raw,
                        "hot_reloaded": reloaded,
                    }))?
                );
            } else if removed {
                println!(
                    "\n  {} Reset {} back to default ({}).\n",
                    "✓".green().bold(),
                    def.key.bold(),
                    def.default_raw.cyan()
                );
            } else {
                println!(
                    "\n  {} {} was already using its default ({}).\n",
                    "ℹ".cyan(),
                    def.key.bold(),
                    def.default_raw
                );
            }
            Ok(())
        }
        SettingsCmd::Explain { key, json } => {
            let resolver = Resolver::from_process()?;
            let r = resolver.resolve(&key)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r.to_json())?);
            } else {
                println!();
                println!("  {}", r.def.key.cyan().bold());
                println!("  {}", r.def.description);
                println!();
                println!("    {}  {} ({})", "Current: ".dimmed(), r.value.to_raw().bold(), r.source);
                println!("    {}  {}", "Default: ".dimmed(), r.def.default_raw);
                println!("    {}  {}", "Type:    ".dimmed(), r.def.kind);
                println!("    {}  {}", "Env var: ".dimmed(), r.def.env);
                println!(
                    "    {}  {}",
                    "Apply:   ".dimmed(),
                    if r.def.hot_reload {
                        "instant live hot-reload"
                    } else {
                        "requires `sp restart`"
                    }
                );
                println!();
            }
            Ok(())
        }
        SettingsCmd::Path { json } => {
            let paths = AppPaths::discover()?;
            let p = paths.settings_file();
            if json {
                println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "path": p }))?);
            } else {
                println!("{}", p.display());
            }
            Ok(())
        }
    }
}

pub fn try_hot_reload() -> bool {
    let Ok(paths) = AppPaths::discover() else {
        return false;
    };
    ipc::send_request(
        &paths.socket_path(),
        &IpcRequest::Reload,
        Duration::from_millis(800),
    )
    .is_ok()
}
