//! Theme discovery, switching, and custom TOML theme scaffolding (`sp theme`).

use std::time::Duration;

use anstream::println;
use anyhow::{bail, Context, Result};
use clap::Subcommand;
use owo_colors::OwoColorize;
use sp_core::ipc::{self, IpcRequest};
use sp_core::paths::AppPaths;
use sp_core::settings::{self, Resolver, SettingsFile, TypedValue, BUILTIN_THEMES};
use sp_panel::theme::Theme;

#[derive(Subcommand, Debug)]
pub enum ThemeCmd {
    /// List all built-in and custom user themes.
    #[command(alias = "ls")]
    List,
    /// Activate a built-in or custom theme immediately (with live hot-reload).
    Use { name: String },
    /// Export a theme template to `~/.config/smooth-panel/themes/<name>.toml` for editing.
    Export {
        /// New custom theme name (e.g. `tokyo-night`).
        name: String,
        /// Built-in base palette to copy colors from.
        #[arg(long, default_value = "smooth-dark")]
        from: String,
    },
}

pub fn run(cmd: ThemeCmd) -> Result<()> {
    let paths = AppPaths::discover()?;
    let themes_dir = paths.themes_dir();

    match cmd {
        ThemeCmd::List => {
            let active = Resolver::from_process()?.to_panel_config().theme;
            let all = Theme::list_available(&themes_dir);
            println!();
            println!("  {}", "Available themes".bold());
            for name in all {
                let is_active = name.eq_ignore_ascii_case(&active);
                let is_builtin = BUILTIN_THEMES.iter().any(|b| b.eq_ignore_ascii_case(&name));
                let dot = if is_active {
                    "●".cyan().bold().to_string()
                } else {
                    "○".dimmed().to_string()
                };
                let kind = if is_builtin { "built-in" } else { "custom" };
                println!("    {dot} {:<18} {}", name, kind.dimmed());
            }
            println!();
            println!(
                "  {} {}",
                "Custom themes directory:".dimmed(),
                themes_dir.display()
            );
            println!();
        }
        ThemeCmd::Use { name } => {
            let available = Theme::list_available(&themes_dir);
            if !available.iter().any(|t| t.eq_ignore_ascii_case(&name)) {
                bail!(
                    "theme `{name}` not found. Available: {}\nScaffold a custom theme with `sp theme export {name}`.",
                    available.join(", ")
                );
            }
            let def = settings::require_def("panel.theme")?;
            let mut file = SettingsFile::load_default()?;
            file.set(def, TypedValue::String(name.clone()));
            file.save()?;
            let reloaded = ipc::send_request(
                &paths.socket_path(),
                &IpcRequest::Reload,
                Duration::from_secs(2),
            )
            .is_ok();
            println!(
                "  {} Switched theme to {}{}",
                "✓".green().bold(),
                name.cyan().bold(),
                if reloaded { " (live reloaded)" } else { "" }
            );
        }
        ThemeCmd::Export { name, from } => {
            if name.trim().is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
                bail!("invalid theme name `{name}`");
            }
            std::fs::create_dir_all(&themes_dir)
                .with_context(|| format!("creating {}", themes_dir.display()))?;
            let mut base = Theme::by_name(&from);
            base.name = name.clone();
            let dest = themes_dir.join(format!("{name}.toml"));
            std::fs::write(&dest, base.to_toml_string())
                .with_context(|| format!("writing {}", dest.display()))?;
            println!(
                "  {} Exported theme template to {}",
                "✓".green().bold(),
                dest.display()
            );
            println!(
                "    Edit the hex colors, then activate with: {}",
                format!("sp theme use {name}").cyan()
            );
        }
    }
    Ok(())
}
