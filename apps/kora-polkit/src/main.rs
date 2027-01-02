//! `kora-polkit` (`kpolkit`) CLI entrypoint.

#![forbid(unsafe_code)]

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_polkit::locate_polkit_helper;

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
    /// Check PolicyKit helper presence and Wayland readiness.
    Doctor,
}

fn main() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    match cli.command.unwrap_or(Commands::Doctor) {
        Commands::Doctor => {
            println!("KoraPolkit v{}", env!("CARGO_PKG_VERSION"));
            println!("  polkit_helper: {:?}", locate_polkit_helper());
            println!("  systemd note:  NoNewPrivileges MUST be omitted/false so setuid helper works");
            Ok(())
        }
    }
}
