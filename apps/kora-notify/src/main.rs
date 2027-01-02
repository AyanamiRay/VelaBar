//! `kora-notify` (`kntf`) standalone CLI & notification utility.

#![forbid(unsafe_code)]

use std::time::Instant;

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_ipc::{AlertKind, BusMessage, KoraBusClient};
use kora_notify::{NotificationCenter, Urgency};

#[derive(Debug, Parser)]
#[command(
    name = "kora-notify",
    about = "KoraNotify — Pure-Wayland Freedesktop notification daemon with Screencast Auto-DND",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Send a notification through KoraNotify / Kora IPC Bus.
    Send {
        summary: String,
        #[arg(default_value = "")]
        body: String,
        #[arg(long)]
        critical: bool,
    },
    /// Show notification daemon readiness.
    Status,
}

fn main() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    match cli.command.unwrap_or(Commands::Status) {
        Commands::Send {
            summary,
            body,
            critical,
        } => {
            let mut center = NotificationCenter::new();
            let urg = if critical {
                Urgency::Critical
            } else {
                Urgency::Normal
            };
            let (id, _) = center.notify("kora-notify", &summary, &body, urg, 5000, Instant::now());
            let _ = KoraBusClient::default_for("kora-notify").send(BusMessage::AlertNotify {
                pane_id: format!("ntf-{id}"),
                kind: AlertKind::CommandDone,
                summary,
                body,
            });
            println!("Notification #{id} queued.");
            Ok(())
        }
        Commands::Status => {
            println!("KoraNotify v{} ready (org.freedesktop.Notifications v1.2, 50-item RAM history)", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}
