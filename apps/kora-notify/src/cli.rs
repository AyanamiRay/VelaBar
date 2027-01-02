//! `kora-notify` (`kntf`) standalone CLI & notification utility.

use std::time::{Duration, Instant};

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_ipc::{AlertKind, BusMessage, KoraBusClient};
use kora_theme::paths::KoraPaths;

use crate::{NotificationCenter, NotifyWaylandToast, Urgency};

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
    /// Send a notification through KoraNotify / Kora IPC Bus (with optional direct Wayland toast).
    Send {
        summary: String,
        #[arg(default_value = "")]
        body: String,
        #[arg(long)]
        critical: bool,
        /// Render a live top-right Wayland notification toast directly from this process.
        #[arg(long)]
        toast: bool,
    },
    /// Show notification daemon readiness.
    Status,
}

pub fn run_cli() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    let paths = KoraPaths::discover()?;
    match cli.command.unwrap_or(Commands::Status) {
        Commands::Send {
            summary,
            body,
            critical,
            toast,
        } => {
            let mut center = NotificationCenter::new();
            let urg = if critical {
                Urgency::Critical
            } else {
                Urgency::Normal
            };
            let (id, _) = center.notify("kora-notify", &summary, &body, urg, 5000, Instant::now());
            let sent = KoraBusClient::new(paths.bus_socket(), "kora-notify")
                .send_fire_and_forget(BusMessage::AlertNotify {
                    pane_id: format!("ntf-{id}"),
                    kind: AlertKind::CommandDone,
                    summary: summary.clone(),
                    body: body.clone(),
                })
                .is_ok();
            if (toast || !sent) && std::env::var_os("WAYLAND_DISPLAY").is_some() {
                if let Some(item) = center.active_items().pop() {
                    let app =
                        NotifyWaylandToast::new(&paths, item, NotifyWaylandToast::default_theme());
                    let _ = kora_wl::run_wayland_app(
                        NotifyWaylandToast::surface_role(),
                        app,
                        Some(Duration::from_millis(5200)),
                    );
                }
            }
            println!("Notification #{id} queued.");
            Ok(())
        }
        Commands::Status => {
            println!(
                "KoraNotify v{} ready (org.freedesktop.Notifications v1.2, 50-item RAM history)",
                env!("CARGO_PKG_VERSION")
            );
            Ok(())
        }
    }
}
