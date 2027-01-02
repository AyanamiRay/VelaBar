//! `kora-wall` (`kwall`) CLI & `Background` layer-shell wallpaper presenter daemon.

#![forbid(unsafe_code)]

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_ipc::KoraBusClient;
use kora_theme::i18n::Lang;
use kora_theme::palette::ThemeMode;
use kora_theme::paths::KoraPaths;
use kora_theme::wallpaper::detect_kde_wallpaper_path;
use kora_wall::apply_wallpaper_and_sync;
use kora_wall::wayland_app::KoraWallWaylandApp;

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
    /// Present the active wallpaper on a `Background` Wayland layer-shell surface (`0 Hz` idle).
    Daemon {
        #[arg(long)]
        image: Option<PathBuf>,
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
        Commands::Daemon { image } => {
            let img = image
                .or_else(|| detect_kde_wallpaper_path(&paths.home_dir, true))
                .unwrap_or_else(|| PathBuf::from("/usr/share/wallpapers/Next/contents/images/1920x1080.png"));
            if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                let app = KoraWallWaylandApp::new(img);
                let _ = kora_wl::run_wayland_app(KoraWallWaylandApp::surface_role(), app, None);
            }
            Ok(())
        }
        Commands::Status => {
            println!(
                "KoraWall v{} ready (Background layer-shell + wp_viewporter + OKLCH sync)",
                env!("CARGO_PKG_VERSION")
            );
            Ok(())
        }
    }
}
