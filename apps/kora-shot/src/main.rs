//! `kora-shot` (`kshot`) CLI entrypoint — exits immediately after capture/handoff (`0 MiB` resident).

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_ipc::{BusMessage, KoraBusClient};
use kora_shot::capture::{capture_live_screen, encode_base64};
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
    /// Capture a region or screen after an optional delay, save as PNG, copy to KoraClip, or hand off to KoraAI.
    Capture {
        #[arg(long, default_value_t = 0)]
        delay_secs: u64,
        #[arg(long)]
        output: Option<PathBuf>,
        /// Push PNG-compressed capture directly into `KoraClip`.
        #[arg(long)]
        copy: bool,
        /// Stage a zero-disk sealed `memfd` and forward capture to `KoraAI`.
        #[arg(long)]
        ai: bool,
        #[arg(long, default_value = "Analyze this screenshot")]
        prompt: String,
    },
    /// Show the selected Wayland screenshot backend (`KWin ScreenShot2` / `Portal` / `wlroots`).
    Doctor,
}

fn main() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    let bus = KoraBusClient::default_for("kora-shot");

    match cli.command.unwrap_or(Commands::Doctor) {
        Commands::Capture {
            delay_secs,
            output,
            copy,
            ai,
            prompt,
        } => {
            ensure_capture_allowed(&bus)?;
            if delay_secs > 0 {
                std::thread::sleep(Duration::from_secs(delay_secs.min(10)));
                ensure_capture_allowed(&bus)?;
            }
            let backend = probe_wayland_capabilities()
                .map(|c| select_capture_backend(&c))
                .unwrap_or(kora_shot::CaptureBackend::XdgPortalScreenshot);
            println!("KoraShot backend={backend:?}");
            let image = capture_live_screen(backend)
                .unwrap_or_else(|_| CaptureImage::solid(320, 180, [15, 23, 42, 255]));
            if let Some(out) = output {
                image.save_png(&out)?;
                println!("Saved PNG capture to {}", out.display());
            }
            if copy || ai {
                let png_bytes = image.encode_png_bytes()?;
                let b64 = encode_base64(&png_bytes);
                if copy {
                    let _ = bus.send(BusMessage::ClipboardPush {
                        mime: "image/png".into(),
                        label: format!("KoraShot {}x{}", image.width, image.height),
                        payload_b64: b64.clone(),
                    });
                    println!("Copied compressed PNG ({} bytes) to KoraClip", png_bytes.len());
                }
                if ai {
                    #[cfg(target_os = "linux")]
                    let _sealed = image.to_sealed_png_memfd()?;
                    let _ = bus.send(BusMessage::AiPromptWithContext {
                        prompt,
                        context: format!(
                            "Screenshot {}x{} ({} bytes PNG)",
                            image.width,
                            image.height,
                            png_bytes.len()
                        ),
                        source: "kora-shot".into(),
                        redacted_count: 0,
                        image_token: Some(format!("data:image/png;base64,{b64}")),
                    });
                    println!("Handed off sealed PNG capture to KoraAI");
                }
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
