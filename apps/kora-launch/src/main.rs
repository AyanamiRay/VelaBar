//! `kora-launch` (`klaunch`) CLI entrypoint.

#![forbid(unsafe_code)]

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_ipc::{BusMessage, KoraBusClient};
use kora_launch::{eval_calc, parse_query_mode, rank_apps, scan_desktop_entries, LauncherMode};

#[derive(Debug, Parser)]
#[command(
    name = "kora-launch",
    about = "KoraLaunch — Pure-Wayland fuzzy launcher with Pinyin, SSH, Clipboard, Calc, and AI modes",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Open the launcher overlay optionally pre-filled with a mode prefix (`@`, `:`, `/`, `=`, `?`, `>`).
    Open {
        #[arg(long, default_value = "")]
        prefix: String,
    },
    /// Query applications / calculator / AI directly from the CLI.
    Search { query: String },
    /// Evaluate a scientific or radix math expression.
    Calc { expr: String },
}

fn main() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    match cli.command.unwrap_or(Commands::Open { prefix: String::new() }) {
        Commands::Open { prefix } => {
            let _ = KoraBusClient::default_for("kora-launch")
                .send(BusMessage::LauncherOpen { prefix: prefix.clone() });
            if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                if let Ok(paths) = kora_theme::paths::KoraPaths::discover() {
                    let app = kora_launch::wayland_app::KoraLaunchWaylandApp::new(&paths, &prefix);
                    let role = kora_launch::wayland_app::KoraLaunchWaylandApp::surface_role();
                    if kora_wl::run_wayland_app(role, app, None).is_ok() {
                        return Ok(());
                    }
                }
            }
            println!("KoraLaunch overlay ready (prefix='{prefix}')");
            Ok(())
        }
        Commands::Search { query } => {
            let (mode, rest) = parse_query_mode(&query);
            match mode {
                LauncherMode::Calculator => {
                    let res = eval_calc(rest)?;
                    println!(
                        "{} (hex={:?}, bin={:?})",
                        res.formatted, res.hex, res.binary
                    );
                }
                LauncherMode::QuickAi => {
                    let redacted = kora_redact::redact(rest, true);
                    let _ = KoraBusClient::default_for("kora-launch").send(
                        BusMessage::AiPromptWithContext {
                            prompt: redacted.redacted_text.clone(),
                            context: String::new(),
                            source: "kora-launch".into(),
                            redacted_count: redacted.count,
                            image_token: None,
                        },
                    );
                    println!("Dispatched quick AI prompt ({} secrets redacted)", redacted.count);
                }
                _ => {
                    let apps = scan_desktop_entries(&[]);
                    for app in rank_apps(&apps, rest) {
                        println!("{:<24} {}", app.name, app.exec);
                    }
                }
            }
            Ok(())
        }
        Commands::Calc { expr } => {
            let res = eval_calc(&expr)?;
            println!("{}", res.formatted);
            Ok(())
        }
    }
}
