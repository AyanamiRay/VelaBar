//! `kora-clip` (`kclip`) standalone CLI entrypoint.

#![forbid(unsafe_code)]

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_clip::ClipboardStore;

#[derive(Debug, Parser)]
#[command(
    name = "kora-clip",
    about = "KoraClip — RAM-only Wayland clipboard history & KoraShot persistence host",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Inspect clipboard limits and security filters.
    Status,
    /// Test whether a candidate text snippet would be accepted or skipped as a secret.
    Check { text: String },
}

fn main() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    match cli.command.unwrap_or(Commands::Status) {
        Commands::Status => {
            println!(
                "KoraClip v{} (RAM-only: <= {} text, <= {} PNGs, <= {} MiB, password-manager & secret skip enabled)",
                env!("CARGO_PKG_VERSION"),
                kora_clip::MAX_TEXT_ITEMS,
                kora_clip::MAX_IMAGE_ITEMS,
                kora_clip::MAX_TOTAL_BYTES / (1024 * 1024)
            );
            Ok(())
        }
        Commands::Check { text } => {
            let mut store = ClipboardStore::new();
            let accepted = store.push_text(&text, &["text/plain"], false).is_some();
            println!("accepted={accepted}");
            Ok(())
        }
    }
}
