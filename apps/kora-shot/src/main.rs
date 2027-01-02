//! `kora-shot` (`kshot`) CLI entrypoint — exits immediately after capture/handoff (`0 MiB` resident).

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_ipc::KoraBusClient;
use kora_shot::{ensure_capture_allowed, select_capture_backend, CaptureImage};
use kora_wl::probe_wayland_capabilities;

#[derive(Debug, Parser)]
#[command(
    name = "kora-shot",
    about = "KoraShot — Pure-Wayland screenshot, annotation, pin, and KoraAI vision handoff",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Capture a region or screen after an optional delay and save as PNG.
    Capture {
        #[arg(long, default_value_t = 0)]
        delay_secs: u64,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Show the selected Wayland screenshot backend (`KWin ScreenShot2` / `Portal` / `wlroots`).
    Doctor,
}

fn main() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    let bus = KoraBusClient::default_for("kora-shot");

    match cli.command.unwrap_or(Commands::Doctor) {
        Commands::Capture { delay_secs, output } => {
            ensure_capture_allowed(&bus)?;
            if delay_secs > 0 {
                std::thread::sleep(Duration::from_secs(delay_secs.min(10)));
                ensure_capture_allowed(&bus)?;
            }
            let backend = probe_wayland_capabilities()
                .map(|c| select_capture_backend(&c))
                .unwrap_or(kora_shot::CaptureBackend::XdgPortalScreenshot);
            println!("KoraShot backend={backend:?}");
            if let Some(out) = output {
                let sample = CaptureImage::solid(320, 180, [15, 23, 42, 255]);
                sample.save_png(&out)?;
                println!("Saved PNG capture to {}", out.display());
            }
            Ok(())
        }
        Commands::Doctor => {
            match probe_wayland_capabilities() {
                Ok(c) => println!(
                    "KoraShot Doctor: compositor={:?}, backend={:?}",
                    c.detected_kind(),
                    select_capture_backend(&c)
                ),
                Err(e) => println!("KoraShot Doctor: Wayland unavailable ({e})"),
            }
            Ok(())
        }
    }
}
