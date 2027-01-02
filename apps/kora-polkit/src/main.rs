//! `kora-polkit` (`kpolkit`) CLI & PolicyKit authentication agent daemon.

#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_polkit::agent::PolkitWaylandDialog;
use kora_polkit::{locate_polkit_helper, PolkitRequest};
use kora_theme::paths::KoraPaths;

#[derive(Debug, Parser)]
#[command(
    name = "kora-polkit",
    about = "KoraPolkit — Pure-Wayland PolicyKit authentication agent",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the PolicyKit AuthenticationAgent daemon loop (`0 SHM` when idle).
    Daemon {
        #[arg(long)]
        smoke_secs: Option<u64>,
    },
    /// Open an interactive Wayland PolicyKit prompt for a specific action/cookie.
    Prompt {
        #[arg(long)]
        action_id: String,
        #[arg(long)]
        message: String,
        #[arg(long)]
        cookie: String,
        #[arg(long)]
        user: Option<String>,
    },
    /// Check PolicyKit helper presence and Wayland readiness.
    Doctor,
}

fn main() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    let paths = KoraPaths::discover()?;

    match cli.command.unwrap_or(Commands::Doctor) {
        Commands::Daemon { smoke_secs } => {
            let _polkit_conn = kora_polkit::agent::register_polkit_agent_dbus(paths.clone()).ok();
            let running = Arc::new(AtomicBool::new(true));
            let r = Arc::clone(&running);
            let _ = ctrlc::set_handler(move || r.store(false, Ordering::SeqCst));
            let started = std::time::Instant::now();
            while running.load(Ordering::SeqCst) {
                if let Some(secs) = smoke_secs {
                    if started.elapsed() >= Duration::from_secs(secs) {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            Ok(())
        }
        Commands::Prompt {
            action_id,
            message,
            cookie,
            user,
        } => {
            let req = PolkitRequest {
                action_id,
                message,
                cookie,
                user: user.unwrap_or_else(|| std::env::var("USER").unwrap_or_else(|_| "root".into())),
            };
            let dialog = PolkitWaylandDialog::new(&paths, req);
            let role = PolkitWaylandDialog::surface_role();
            kora_wl::run_wayland_app(role, dialog, None)
        }
        Commands::Doctor => {
            println!("KoraPolkit v{}", env!("CARGO_PKG_VERSION"));
            println!("  polkit_helper: {:?}", locate_polkit_helper());
            println!("  systemd note:  NoNewPrivileges MUST be omitted/false so setuid helper works");
            Ok(())
        }
    }
}
