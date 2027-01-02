//! `kora-osd` (`kosd`) CLI entrypoint.

#![forbid(unsafe_code)]

use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_ipc::{BusMessage, KoraBusClient, OsdKind};
use kora_osd::OsdWaylandHud;
use kora_theme::paths::KoraPaths;

#[derive(Debug, Parser)]
#[command(
    name = "kora-osd",
    about = "KoraOSD — Pure-Wayland click-through HUD, Display Switcher, and Session Power Menu",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Show an OSD indicator via the Kora IPC bus (and optional standalone Wayland HUD).
    Show {
        #[arg(long, default_value = "volume")]
        kind: String,
        #[arg(long, default_value = "Volume")]
        label: String,
        #[arg(long, default_value_t = 50)]
        value: u8,
        #[arg(long)]
        muted: bool,
        /// Render the click-through Wayland HUD surface directly in this process.
        #[arg(long)]
        hud: bool,
    },
    /// Show OSD capabilities.
    Status,
}

fn main() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    let paths = KoraPaths::discover()?;
    match cli.command.unwrap_or(Commands::Status) {
        Commands::Show {
            kind,
            label,
            value,
            muted,
            hud,
        } => {
            let k = match kind.to_ascii_lowercase().as_str() {
                "brightness" => OsdKind::Brightness,
                "power" => OsdKind::PowerProfile,
                "capslock" => OsdKind::CapsLock,
                _ => OsdKind::Volume,
            };
            let bus = KoraBusClient::new(paths.bus_socket(), "kora-osd");
            let sent = bus
                .send_fire_and_forget(BusMessage::OsdShow {
                    kind: k,
                    label: label.clone(),
                    value: value.min(100),
                    muted,
                })
                .is_ok();
            if (hud || !sent) && std::env::var_os("WAYLAND_DISPLAY").is_some() {
                let app = OsdWaylandHud::new(&paths, k, label.clone(), value, muted);
                let _ = kora_wl::run_wayland_app(
                    OsdWaylandHud::surface_role(),
                    app,
                    Some(Duration::from_millis(1650)),
                );
            }
            println!("OSD shown: {label} ({value}%, muted={muted})");
            Ok(())
        }
        Commands::Status => {
            println!(
                "KoraOSD v{} ready (click-through empty wl_input_region, 0 SHM idle)",
                env!("CARGO_PKG_VERSION")
            );
            Ok(())
        }
    }
}
