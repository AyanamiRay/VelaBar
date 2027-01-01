//! Unified entrypoint for `smooth-panel` (also invoked as `sp`).
//!
//! Follows `SmooAI/smooth`'s CLI conventions:
//! - Grouped branded top-level `--help` (`--help-full` for raw clap output)
//! - Universal `ai` markdown guide (`sp ai`, `sp settings ai`, `sp service ai`, …)
//! - Clean exit codes & concise actionable errors

mod boot_ui;
mod daemon;
mod doctor;
mod gnome_cmd;
mod help;
mod panel_cmd;
mod service_cmd;
mod settings_cmd;
mod theme_cmd;
mod tui_cmd;
mod widget_cmd;

use std::path::PathBuf;
use std::process::ExitCode;

use anstream::eprintln;
use anyhow::Result;
use clap::{Parser, Subcommand};
use owo_colors::OwoColorize;

use crate::daemon::UpOpts;
use crate::gnome_cmd::GnomeCmd;
use crate::panel_cmd::PinCmd;
use crate::service_cmd::ServiceCmd;
use crate::settings_cmd::SettingsCmd;
use crate::theme_cmd::ThemeCmd;
use crate::widget_cmd::WidgetCmd;

#[derive(Parser, Debug)]
#[command(
    name = "sp",
    version,
    about = "Fast, bug-free Rust taskbar manager for Debian replacing gnome-panel",
    disable_help_subcommand = true
)]
pub struct Cli {
    /// Print the raw clap help instead of the grouped overview.
    #[arg(long, hide = true)]
    help_full: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Start smooth-panel (with automatic crash/hang recovery supervisor).
    Up {
        /// Run in the foreground (used by systemd and debugging).
        #[arg(long)]
        foreground: bool,
        /// Wait patiently for the X11 display server at boot/login.
        #[arg(long)]
        wait_display: bool,
        /// Run the panel directly without the supervisor wrapper.
        #[arg(long)]
        no_supervisor: bool,
        /// Dump the initial rendered panel frame to a PNG file (for testing/screenshots).
        #[arg(long, hide = true)]
        dump_png: Option<PathBuf>,
        /// Auto-exit after N milliseconds (for headless CI verification).
        #[arg(long, hide = true)]
        exit_after_ms: Option<u64>,
    },
    /// Stop smooth-panel and its entire process tree cleanly.
    Down,
    /// Restart smooth-panel cleanly without breaking tray apps.
    Restart,
    /// Show live panel health, geometry, windows, autostart, and gnome-panel status.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Hot-reload `settings.toml` into the running panel immediately.
    Reload,
    /// Reversibly replace or restore Debian's `gnome-panel` (no sudo required).
    Gnome {
        #[command(subcommand)]
        cmd: GnomeCmd,
    },
    /// Manage zero-bug Debian boot autostart (XDG Panel-phase + systemd user unit).
    Service {
        #[command(subcommand)]
        cmd: ServiceCmd,
    },
    /// Diagnose X11 display, autostart, gnome-panel conflicts, and auto-fix with `--fix`.
    Doctor {
        /// Automatically repair fixable issues (stale sockets, autostart, gnome-panel).
        #[arg(long)]
        fix: bool,
        #[arg(long)]
        json: bool,
    },
    /// Inspect and update typed panel settings (`settings.toml`) with live hot-reload.
    Settings {
        #[command(subcommand)]
        cmd: SettingsCmd,
    },
    /// Interactive terminal configurator with live taskbar preview.
    Tui,
    /// List, switch, or export custom TOML color themes.
    Theme {
        #[command(subcommand)]
        cmd: ThemeCmd,
    },
    /// Manage user-defined custom shell-command widgets (`widgets.toml`).
    Widget {
        #[command(subcommand)]
        cmd: WidgetCmd,
    },
    /// Pin or unpin quick-launch applications on the taskbar.
    Pin {
        #[command(subcommand)]
        cmd: PinCmd,
    },
    /// Toggle the interactive Application Launcher popup (ideal for Super keybinding).
    Launcher,
    /// List open X11 windows tracked by the taskbar.
    Windows {
        #[arg(long)]
        json: bool,
    },
    /// Focus / raise an open window by hex ID (`0x...`) or title/class substring.
    Focus { query: String },
    /// Gracefully close an open window by hex ID (`0x...`) or title/class substring.
    Close { query: String },
    /// Switch active virtual desktop (1-based workspace number).
    Workspace { number: u32 },
    /// Print an unstyled markdown reference guide for any command (`sp <cmd> ai`).
    Ai {
        /// Optional subcommand path (e.g. `settings`, `service`, `gnome`).
        path: Vec<String>,
    },
    /// Internal worker process spawned by the supervisor.
    #[command(hide = true)]
    PanelRun {
        #[arg(long)]
        wait_display: bool,
        #[arg(long)]
        dump_png: Option<PathBuf>,
        #[arg(long)]
        exit_after_ms: Option<u64>,
    },
}

fn main() -> ExitCode {
    init_logging();

    let raw_args: Vec<String> = std::env::args().collect();

    // Intercept Smooth-style bare `--help` / `-h` (top-level only) for grouped Presence help
    if raw_args.len() == 1 || (raw_args.len() == 2 && matches!(raw_args[1].as_str(), "-h" | "--help"))
    {
        help::print_top_level_help();
        return ExitCode::SUCCESS;
    }

    // Intercept Smooth-style `<cmd> ... ai` anywhere at the tail (e.g. `sp settings ai`)
    if raw_args.len() >= 3
        && raw_args.last().map(String::as_str) == Some("ai")
        && raw_args[1] != "ai"
    {
        let path: Vec<String> = raw_args[1..raw_args.len() - 1]
            .iter()
            .filter(|a| !a.starts_with('-'))
            .cloned()
            .collect();
        help::print_ai_guide(&path);
        return ExitCode::SUCCESS;
    }

    // Intercept `--help-full`
    if raw_args.iter().any(|a| a == "--help-full") {
        let mut cmd = <Cli as clap::CommandFactory>::command();
        let _ = cmd.print_long_help();
        println!();
        return ExitCode::SUCCESS;
    }

    let cli = Cli::parse();
    match dispatch(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("\n  {} {err:#}\n", "✗".red().bold());
            ExitCode::FAILURE
        }
    }
}

fn dispatch(cli: Cli) -> Result<()> {
    let Some(command) = cli.command else {
        help::print_top_level_help();
        return Ok(());
    };

    match command {
        Commands::Up {
            foreground,
            wait_display,
            no_supervisor,
            dump_png,
            exit_after_ms,
        } => daemon::cmd_up(UpOpts {
            foreground,
            wait_display,
            no_supervisor,
            dump_png,
            exit_after_ms,
        }),
        Commands::Down => daemon::cmd_down(),
        Commands::Restart => daemon::cmd_restart(),
        Commands::Status { json } => daemon::cmd_status(json),
        Commands::Reload => panel_cmd::cmd_reload(),
        Commands::Gnome { cmd } => gnome_cmd::run(cmd),
        Commands::Service { cmd } => service_cmd::run(cmd),
        Commands::Doctor { fix, json } => doctor::run(fix, json),
        Commands::Settings { cmd } => settings_cmd::run(cmd),
        Commands::Tui => tui_cmd::run(),
        Commands::Theme { cmd } => theme_cmd::run(cmd),
        Commands::Widget { cmd } => widget_cmd::run(cmd),
        Commands::Pin { cmd } => panel_cmd::cmd_pin(cmd),
        Commands::Launcher => panel_cmd::cmd_launcher(),
        Commands::Windows { json } => panel_cmd::cmd_windows(json),
        Commands::Focus { query } => panel_cmd::cmd_focus(&query),
        Commands::Close { query } => panel_cmd::cmd_close(&query),
        Commands::Workspace { number } => panel_cmd::cmd_workspace(number),
        Commands::Ai { path } => {
            help::print_ai_guide(&path);
            Ok(())
        }
        Commands::PanelRun {
            wait_display,
            dump_png,
            exit_after_ms,
        } => daemon::cmd_panel_run(wait_display, dump_png, exit_after_ms),
    }
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .without_time()
        .try_init();
}
