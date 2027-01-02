//! `kora-polkit` (`kpolkit`) CLI & PolicyKit authentication agent daemon.


use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::{Parser, Subcommand};
use crate::agent::PolkitWaylandDialog;
use crate::{locate_polkit_helper, PolkitRequest};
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
    /// Run the PolicyKit AuthenticationAgent daemon loop (`0 Hz` & `0 SHM` when idle).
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

pub fn run_cli() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    let paths = KoraPaths::discover()?;

    match cli.command.unwrap_or(Commands::Doctor) {
        Commands::Daemon { smoke_secs } => {
            let _polkit_conn = crate::agent::register_polkit_agent_dbus(paths.clone()).ok();
            let stop = Arc::new((Mutex::new(false), Condvar::new()));
            let stop_cb = Arc::clone(&stop);
            let _ = ctrlc::set_handler(move || {
                let (lock, cvar) = &*stop_cb;
                if let Ok(mut g) = lock.lock() {
                    *g = true;
                    cvar.notify_all();
                }
            });
            let (lock, cvar) = &*stop;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            let started = Instant::now();
            while !*stopped {
                if let Some(secs) = smoke_secs {
                    let rem = Duration::from_secs(secs).saturating_sub(started.elapsed());
                    if rem.is_zero() {
                        break;
                    }
                    let (g, _) = cvar.wait_timeout(stopped, rem).unwrap_or_else(|e| e.into_inner());
                    stopped = g;
                } else {
                    stopped = cvar.wait(stopped).unwrap_or_else(|e| e.into_inner());
                }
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
