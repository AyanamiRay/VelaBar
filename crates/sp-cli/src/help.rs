//! Grouped Presence top-level help + universal `ai` markdown explainer.
//!
//! Directly modeled on `SmooAI/smooth`'s `crates/smooth-cli/src/help.rs`:
//! - Bare `sp --help` renders a crisp grouped command map instead of a flat wall.
//! - A unit test (`help_sync`) checks BOTH directions against the clap `Command`
//!   tree so the curated help table can NEVER drift out of sync.
//! - `sp ai` or `sp <subcommand> ai` prints an unstyled markdown reference guide
//!   for humans or coding agents.

use anstream::println;
use clap::CommandFactory;
use owo_colors::OwoColorize;

use crate::boot_ui;
use crate::Cli;

/// Curated top-level help groups: `(section, &[(command, one-liner)])`.
pub const SECTIONS: &[(&str, &[(&str, &str)])] = &[
    (
        "Panel lifecycle — Smooth supervisor & health",
        &[
            ("up", "start smooth-panel (with crash/hang auto-recovery supervisor)"),
            ("down", "stop smooth-panel and its entire process tree cleanly"),
            ("restart", "restart the taskbar cleanly without losing tray apps"),
            ("status", "live health, monitor geometry, windows, and resource snapshot"),
            ("reload", "hot-reload settings.toml into the running panel"),
        ],
    ),
    (
        "Debian desktop & autostart",
        &[
            ("gnome", "reversibly replace or restore Debian's buggy gnome-panel"),
            ("service", "zero-bug boot autostart (XDG Panel-phase + systemd graphical-session)"),
            ("doctor", "diagnose X11/autostart/gnome-panel issues and auto-fix (--fix)"),
        ],
    ),
    (
        "Configuration & daily control",
        &[
            ("settings", "typed TOML settings with instant hot-reload (list/show/set/unset/explain)"),
            ("tui", "interactive terminal configurator with real-time taskbar preview"),
            ("theme", "list, activate, or export custom TOML color themes"),
            ("widget", "add, list, or remove custom shell-command taskbar widgets"),
            ("pin", "pin or unpin quick-launch applications on the taskbar"),
            ("launcher", "toggle the interactive App Launcher popup (bind to Super key)"),
            ("windows", "list open X11 windows tracked by the taskbar"),
            ("focus", "focus / raise a window by ID or title substring"),
            ("close", "gracefully close a window by ID or title substring"),
            ("workspace", "switch active virtual desktop (1-based index)"),
        ],
    ),
    (
        "Documentation",
        &[("ai", "print a concise markdown guide for any command (`sp <cmd> ai`)")],
    ),
];

const EXAMPLES: &[(&str, &[&str])] = &[
    (
        "",
        &[
            "sp gnome replace                      # safely disable gnome-panel & start smooth-panel",
            "sp service install                    # enable bug-free boot autostart on Debian",
            "sp tui                                # open interactive live-preview configurator",
            "sp theme export my-theme              # scaffold a custom TOML theme",
            "sp widget add gpu \"echo 42C\" --prefix \"GPU \"",
            "sp settings set panel.autohide intellihide",
            "sp doctor --fix                       # verify display, autostart, and fix conflicts",
        ],
    ),
    (
        "theme",
        &[
            "sp theme list",
            "sp theme use catppuccin",
            "sp theme export tokyo-night --from smooth-dark",
        ],
    ),
    (
        "widget",
        &[
            "sp widget list",
            "sp widget add weather \"curl -s 'wttr.in?format=%t'\" --interval 600",
            "sp widget rm weather",
        ],
    ),
    (
        "settings",
        &[
            "sp settings list",
            "sp settings set panel.height 40",
            "sp settings set panel.theme catppuccin",
            "sp settings explain panel.position",
            "sp settings unset panel.height",
        ],
    ),
    (
        "service",
        &[
            "sp service install                  # auto-configure XDG Panel-phase + systemd user unit",
            "sp service status",
            "sp service logs -f",
            "sp service uninstall",
        ],
    ),
    (
        "gnome",
        &[
            "sp gnome status",
            "sp gnome replace                    # reversible user-level replacement (no sudo)",
            "sp gnome restore                    # restore original gnome-panel cleanly",
        ],
    ),
    (
        "pin",
        &[
            "sp pin ls",
            "sp pin add firefox-esr",
            "sp pin add org.gnome.Terminal",
            "sp pin rm firefox-esr",
        ],
    ),
];

/// Render the branded grouped top-level help screen.
pub fn print_top_level_help() {
    println!();
    println!(
        "  {} {}  {}",
        "✻".cyan().bold(),
        boot_ui::wordmark(),
        format!("v{}", env!("CARGO_PKG_VERSION")).dimmed()
    );
    println!(
        "  {}",
        "Fast, bug-free Rust taskbar manager for Debian replacing gnome-panel.".dimmed()
    );
    println!();
    println!("  {} {}", "Usage:".bold(), "sp <command> [options]".cyan());
    println!();

    let max_len = SECTIONS
        .iter()
        .flat_map(|(_, rows)| rows.iter().map(|(c, _)| c.len()))
        .max()
        .unwrap_or(10);

    for (section, rows) in SECTIONS {
        println!("  {}", section.bold());
        for (cmd, desc) in *rows {
            let pad = " ".repeat(max_len - cmd.len() + 3);
            println!("    {}{}{}", cmd.cyan(), pad, desc.dimmed());
        }
        println!();
    }

    println!(
        "  {}  {} · {} · {}",
        "Tips:".bold(),
        "sp <cmd> --help".cyan(),
        "sp <cmd> ai".cyan(),
        "sp --help-full".cyan()
    );
    println!();
}

/// Render an unstyled markdown guide for `path` (e.g. `&[]` for root or `&["settings"]`).
pub fn print_ai_guide(path: &[String]) {
    let root = Cli::command();
    let mut current = &root;
    let mut resolved = Vec::new();

    for seg in path {
        if let Some(sub) = current
            .get_subcommands()
            .find(|s| s.get_name() == seg || s.get_all_aliases().any(|a| a == seg))
        {
            resolved.push(sub.get_name().to_string());
            current = sub;
        } else {
            break;
        }
    }

    let key = resolved.join(" ");
    let title = if key.is_empty() {
        "sp (smooth-panel)".to_string()
    } else {
        format!("sp {key}")
    };

    println!("# {title}");
    println!();
    if let Some(about) = current.get_about() {
        println!("{about}");
        println!();
    }

    let subs: Vec<_> = current
        .get_subcommands()
        .filter(|s| !s.is_hide_set())
        .collect();
    if !subs.is_empty() {
        println!("## Subcommands");
        println!();
        for s in subs {
            let about = s
                .get_about()
                .map(ToString::to_string)
                .unwrap_or_default();
            println!("- `{}` — {about}", s.get_name());
        }
        println!();
    }

    let args: Vec<_> = current
        .get_arguments()
        .filter(|a| !a.is_hide_set() && a.get_id() != "help" && a.get_id() != "version")
        .collect();
    if !args.is_empty() {
        println!("## Flags & Arguments");
        println!();
        for a in args {
            let name = if let Some(l) = a.get_long() {
                format!("--{l}")
            } else {
                format!("<{}>", a.get_id())
            };
            let help = a.get_help().map(ToString::to_string).unwrap_or_default();
            println!("- `{name}` — {help}");
        }
        println!();
    }

    if let Some((_, exs)) = EXAMPLES.iter().find(|(k, _)| *k == key) {
        println!("## Examples");
        println!();
        println!("```bash");
        for ex in *exs {
            println!("{ex}");
        }
        println!("```");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Bidirectional sync test (just like SmooAI/smooth's `help_sync`):
    /// guarantees our curated grouped help screen matches every visible clap subcommand.
    #[test]
    fn help_sync_matches_clap_tree_in_both_directions() {
        let cmd = Cli::command();
        let clap_cmds: BTreeSet<String> = cmd
            .get_subcommands()
            .filter(|s| !s.is_hide_set())
            .map(|s| s.get_name().to_string())
            .collect();

        let curated: BTreeSet<String> = SECTIONS
            .iter()
            .flat_map(|(_, rows)| rows.iter().map(|(c, _)| (*c).to_string()))
            .collect();

        let missing: Vec<_> = clap_cmds.difference(&curated).collect();
        let extra: Vec<_> = curated.difference(&clap_cmds).collect();

        assert!(missing.is_empty(), "clap subcommands missing from SECTIONS: {missing:?}");
        assert!(extra.is_empty(), "curated SECTIONS rows not in clap: {extra:?}");
    }
}
