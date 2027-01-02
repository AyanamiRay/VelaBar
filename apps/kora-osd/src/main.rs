//! `kora-osd` (`kosd`) CLI entrypoint.

#![forbid(unsafe_code)]

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_ipc::{BusMessage, KoraBusClient, OsdKind};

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
    /// Show an OSD indicator via the Kora IPC bus.
    Show {
        #[arg(long, default_value = "volume")]
        kind: String,
        #[arg(long, default_value = "Volume")]
        label: String,
        #[arg(long, default_value_t = 50)]
        value: u8,
        #[arg(long)]
        muted: bool,
    },
    /// Show OSD capabilities.
    Status,
}

fn main() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    match cli.command.unwrap_or(Commands::Status) {
        Commands::Show {
            kind,
            label,
            value,
            muted,
        } => {
            let k = match kind.to_ascii_lowercase().as_str() {
                "brightness" => OsdKind::Brightness,
                "power" => OsdKind::PowerProfile,
                "capslock" => OsdKind::CapsLock,
                _ => OsdKind::Volume,
            };
            let _ = KoraBusClient::default_for("kora-osd").send(BusMessage::OsdShow {
                kind: k,
                label: label.clone(),
                value: value.min(100),
                muted,
            });
            println!("OSD shown: {label} ({value}%, muted={muted})");
            Ok(())
        }
        Commands::Status => {
            println!("KoraOSD v{} ready (click-through empty wl_input_region, 0 SHM idle)", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}
