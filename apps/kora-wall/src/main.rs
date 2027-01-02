//! `kora-wall` (`kwall`) CLI entrypoint.

#![forbid(unsafe_code)]

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_ipc::KoraBusClient;
use kora_theme::i18n::Lang;
use kora_theme::palette::ThemeMode;
use kora_theme::paths::KoraPaths;
use kora_wall::apply_wallpaper_and_sync;

#[derive(Debug, Parser)]
#[command(
    name = "kora-wall",
    about = "KoraWall — Pure-Wayland wallpaper daemon with KDE KPackage & OKLCH accent sync",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Set wallpaper (PNG file or KDE KPackage dir) and sync OKLCH accent across Kora.
    Set {
        target: String,
        #[arg(long)]
        light: bool,
    },
    /// Show KoraWall readiness.
    Status,
}

fn main() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    let paths = KoraPaths::discover()?;
    match cli.command.unwrap_or(Commands::Status) {
        Commands::Set { target, light } => {
            let mode = if light { ThemeMode::Light } else { ThemeMode::Dark };
            let bus = KoraBusClient::default_for("kora-wall");
            let (resolved, pal) =
                apply_wallpaper_and_sync(&target, mode, Lang::En, &paths.home_dir, Some(&bus))?;
            println!(
                "Wallpaper applied: {} | OKLCH accent={:?} (contrast={}.{} : 1)",
                resolved.display(),
                pal.accent_start,
                pal.contrast_ratio_tenths / 10,
                pal.contrast_ratio_tenths % 10
            );
            Ok(())
        }
        Commands::Status => {
            println!("KoraWall v{} ready (Background layer-shell + wp_viewporter + OKLCH sync)", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}
