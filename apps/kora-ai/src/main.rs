//! `kora-ai` (`kai`) CLI entrypoint.

#![forbid(unsafe_code)]

use std::sync::atomic::AtomicBool;

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_ai::{
    parse_markdown_blocks, stream_completion, AiConfig, AiDrawerState, AttachmentPreview,
    MarkdownBlock,
};
use kora_theme::paths::KoraPaths;

#[derive(Debug, Parser)]
#[command(
    name = "kora-ai",
    about = "KoraAI — Pure-Wayland privacy-first AI drawer & CLI with mandatory secret redaction",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Preview redaction of text/logs before sending to any cloud model.
    PreviewRedact {
        text: String,
        #[arg(long)]
        local: bool,
    },
    /// Send a redacted prompt to the configured AI provider (with offline Ollama fallback).
    Ask {
        prompt: String,
        #[arg(long)]
        incognito: bool,
    },
    /// Search local `ai_history.jsonl` using `nucleo-matcher`.
    History {
        #[arg(default_value = "")]
        query: String,
    },
    /// Open the right-anchored Wayland `Overlay` KoraAI drawer.
    Drawer {
        #[arg(long)]
        context: Option<String>,
    },
    /// Show configured provider and privacy status.
    Status,
}

fn main() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    let paths = KoraPaths::discover()?;
    let _ = paths.ensure_dirs();
    let cfg = AiConfig::load_or_default(&paths.ai_config());

    match cli.command.unwrap_or(Commands::Status) {
        Commands::PreviewRedact { text, local } => {
            let att = AttachmentPreview::prepare("cli", &text, !local);
            println!("Redacted {} sensitive items:", att.redacted.count);
            println!("{}", att.redacted.redacted_text);
            Ok(())
        }
        Commands::Ask { prompt, incognito } => {
            let att = AttachmentPreview::prepare("cli", &prompt, cfg.should_redact_ips());
            if att.redacted.count > 0 {
                eprintln!("[KoraAI] Auto-redacted {} sensitive items before sending.", att.redacted.count);
            }
            let api_key = kora_ai::resolve_api_key(&paths, &cfg);
            let cancel = AtomicBool::new(false);
            let reply = stream_completion(
                &cfg,
                api_key.as_deref().map(String::as_str),
                &att.redacted.redacted_text,
                &cancel,
                |d| {
                    print!("{d}");
                },
            )?;
            println!();
            for b in parse_markdown_blocks(&reply) {
                if let MarkdownBlock::CodeBlock { lang, .. } = b {
                    eprintln!("[KoraAI] Code block detected ({lang}) — ready for safe Copy or Send to KoraShell.");
                }
            }
            let mut drawer = AiDrawerState::new(incognito || cfg.incognito_default);
            drawer.append_history(
                &paths.ai_history_file(),
                kora_ai::HistoryRecord {
                    prompt: att.redacted.redacted_text,
                    reply,
                    model: cfg.model,
                },
            )?;
            Ok(())
        }
        Commands::History { query } => {
            let hits = AiDrawerState::search_history(&paths.ai_history_file(), &query);
            println!("Matching AI history entries: {}", hits.len());
            for h in hits.iter().take(10) {
                println!("  [{}] {}", h.model, h.prompt);
            }
            Ok(())
        }
        Commands::Drawer { context } => {
            if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                let app = kora_ai::wayland_app::KoraAiWaylandApp::new(&paths, cfg, context);
                let role = kora_ai::wayland_app::KoraAiWaylandApp::surface_role();
                return kora_wl::run_wayland_app(role, app, None);
            }
            println!("KoraAI drawer ready (WAYLAND_DISPLAY unavailable)");
            Ok(())
        }
        Commands::Status => {
            println!("KoraAI v{}", env!("CARGO_PKG_VERSION"));
            println!("  provider:  {:?}", cfg.provider);
            println!("  endpoint:  {} (local={})", cfg.endpoint, cfg.is_local_endpoint());
            println!("  model:     {}", cfg.model);
            println!("  vault_key: {} (stored in encrypted vault.enc)", cfg.vault_key_name);
            Ok(())
        }
    }
}
