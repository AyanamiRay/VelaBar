//! `kora` (`kora-ctl` / `kctl`) unified ecosystem control CLI & 3-in-1 `kora daemon`.

#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_ctl::{apply_kde_switch, restore_kde_defaults, KdeSwitchMode, KoraDaemon};
use kora_ipc::{BusMessage, KoraBusClient};
use kora_osd::{DisplayMode, OsdController, SessionAction};
use kora_theme::palette::ThemeMode;
use kora_theme::paths::KoraPaths;
use kora_wl::probe_wayland_capabilities;

#[derive(Debug, Parser)]
#[command(
    name = "kora",
    about = "KoraCtl — Unified CLI & 3-in-1 desktop daemon for the Kora Desktop Ecosystem",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the 3-in-1 Kora daemon (`KoraBusHub` + `KoraNotify` + `KoraOSD` + `KoraClip`).
    Daemon {
        #[arg(long)]
        smoke_secs: Option<u64>,
    },
    /// KDE Plasma 6 safe migration (`switch --mode progressive|pure-kwin` or `restore`).
    Kde {
        #[command(subcommand)]
        action: KdeCmd,
    },
    /// Pure KWin Session Power Menu (`lock`, `logout`, `suspend`, `reboot`, `shutdown`).
    Session {
        action: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Pure KWin Display Switcher (`mirror`, `extend`, `external`, `internal`).
    Display {
        mode: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Full ecosystem health diagnostics (Wayland protocols, IPC, Polkit/Lock helpers, XDG paths).
    Doctor {
        #[arg(long)]
        fix: bool,
    },
    /// Switch or list the 14 built-in Kora themes across the entire desktop + GTK4/Qt bridge.
    Theme {
        #[arg(default_value = "list")]
        name: String,
    },
    /// Display unified `~/.config/kora/` configuration paths.
    Settings,
}

#[derive(Debug, Subcommand)]
enum KdeCmd {
    Switch {
        #[arg(long, default_value = "progressive")]
        mode: String,
        #[arg(long)]
        apply: bool,
    },
    Restore {
        #[arg(long)]
        apply: bool,
    },
}

fn main() -> Result<()> {
    // BusyBox-style Multicall dispatch via argv[0]: shares 100% of .text/.rodata RAM pages
    // across all 12 Kora Desktop Ecosystem components from a single unified binary!
    if let Some(invoked) = std::env::args().next().and_then(|arg0| {
        std::path::Path::new(&arg0)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
    }) {
        match invoked.as_str() {
            "kora-bar" | "kbar" => return kora_bar::cli::run_cli(),
            "kora-shell" | "kshell" => return kora_shell::cli::run_cli(),
            "kora-launch" | "klaunch" => return kora_launch::cli::run_cli(),
            "kora-shot" | "kshot" => return kora_shot::cli::run_cli(),
            "kora-notify" | "kntf" => return kora_notify::cli::run_cli(),
            "kora-clip" | "kclip" => return kora_clip::cli::run_cli(),
            "kora-osd" | "kosd" => return kora_osd::cli::run_cli(),
            "kora-polkit" | "kpolkit" => return kora_polkit::cli::run_cli(),
            "kora-lock" | "klk" => return kora_lock::cli::run_cli(),
            "kora-wall" | "kwall" => return kora_wall::cli::run_cli(),
            "kora-ai" | "kai" => return kora_ai::cli::run_cli(),
            _ => {}
        }
    }

    kora_sys::disable_core_dumps();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let paths = KoraPaths::discover()?;
    let _ = paths.ensure_dirs();

    match cli.command {
        Commands::Daemon { smoke_secs } => {
            let running = Arc::new(AtomicBool::new(true));
            let r = Arc::clone(&running);
            let _ = ctrlc::set_handler(move || {
                r.store(false, Ordering::SeqCst);
            });
            let mut daemon = KoraDaemon::start(&paths.bus_socket())?;
            tracing::info!(socket = %paths.bus_socket().display(), "kora daemon started (3-in-1)");
            let started = Instant::now();
            while running.load(Ordering::SeqCst) {
                let now = Instant::now();
                if daemon.tick(now) {
                    break;
                }
                let smoke_rem = smoke_secs.map(|s| Duration::from_secs(s).saturating_sub(started.elapsed()));
                if smoke_rem == Some(Duration::ZERO) {
                    break;
                }
                let next_expiry = daemon.next_wakeup_timeout(now);
                let wait_timeout = match (smoke_rem, next_expiry) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None, // True 0 Hz infinite kernel poll()!
                };
                let _ = daemon.hub.wait_for_event(wait_timeout);
            }
            Ok(())
        }
        Commands::Kde { action } => match action {
            KdeCmd::Switch { mode, apply } => {
                let m = if mode.eq_ignore_ascii_case("pure-kwin") {
                    KdeSwitchMode::PureKwin
                } else {
                    KdeSwitchMode::Progressive
                };
                for line in apply_kde_switch(&paths.home_dir, m, ThemeMode::Dark, apply)? {
                    println!("  * {line}");
                }
                Ok(())
            }
            KdeCmd::Restore { apply } => {
                for line in restore_kde_defaults(&paths.home_dir, apply)? {
                    println!("  * {line}");
                }
                Ok(())
            }
        },
        Commands::Session { action, dry_run } => {
            let act = match action.to_ascii_lowercase().as_str() {
                "logout" => SessionAction::Logout,
                "suspend" => SessionAction::Suspend,
                "reboot" => SessionAction::Reboot,
                "shutdown" | "poweroff" => SessionAction::Shutdown,
                _ => SessionAction::Lock,
            };
            let (prog, args) = OsdController::session_action_command(act);
            if dry_run {
                println!("Dry-run session action {:?} -> {} {:?}", act, prog, args);
                return Ok(());
            }
            println!("Executing session action {:?} -> {} {:?}", act, prog, args);
            let status = std::process::Command::new(prog).args(args).status()?;
            if !status.success() {
                anyhow::bail!("session action '{prog}' exited with {status}");
            }
            Ok(())
        }
        Commands::Display { mode, dry_run } => {
            let m = match mode.to_ascii_lowercase().as_str() {
                "mirror" => DisplayMode::Mirror,
                "external" => DisplayMode::ExternalOnly,
                "internal" => DisplayMode::InternalOnly,
                _ => DisplayMode::Extend,
            };
            let (prog, args) = OsdController::display_switch_command(m);
            if dry_run {
                println!("Dry-run display switch {:?} -> {} {:?}", m, prog, args);
                return Ok(());
            }
            println!("Executing display switch {:?} -> {} {:?}", m, prog, args);
            let status = std::process::Command::new(prog).args(args).status()?;
            if !status.success() {
                anyhow::bail!("display switch '{prog}' exited with {status}");
            }
            Ok(())
        }
        Commands::Doctor { fix } => {
            if fix {
                paths.ensure_dirs()?;
                println!("Ensured all Kora XDG directories and strict 0700 runtime permissions.");
            }
            println!("Kora Desktop Ecosystem Doctor v{}", env!("CARGO_PKG_VERSION"));
            println!("  config_dir:    {}", paths.config_dir.display());
            println!("  runtime_dir:   {}", paths.runtime_dir.display());
            println!("  bus_socket:    {}", paths.bus_socket().display());
            println!("  polkit_helper: {:?}", kora_polkit::locate_polkit_helper());
            match KoraBusClient::new(paths.bus_socket(), "kora-ctl").send(BusMessage::Ping) {
                Ok(env) => println!("  ipc_bus:       ONLINE ({:?})", env.message),
                Err(_) => println!("  ipc_bus:       OFFLINE"),
            }
            match probe_wayland_capabilities() {
                Ok(c) => {
                    println!("  wayland:       OK ({:?}, outputs={})", c.detected_kind(), c.outputs);
                    println!(
                        "  protocols:     layer_shell=v{} plasma_win=v{} blur=v{} frac_scale=v{} lock=v{} data_ctrl=v{}",
                        c.layer_shell_v,
                        c.clamped_plasma_window_version(),
                        c.kwin_blur_v,
                        c.fractional_scale_v,
                        c.ext_session_lock_v,
                        c.data_control_v
                    );
                }
                Err(e) => println!("  wayland:       UNAVAILABLE ({e})"),
            }
            Ok(())
        }
        Commands::Theme { name } => {
            if name.eq_ignore_ascii_case("list") {
                println!(
                    "Built-in Kora themes ({}):",
                    kora_theme::palette::BUILTIN_THEMES.len()
                );
                for n in kora_theme::palette::BUILTIN_THEMES {
                    let t = kora_theme::palette::KoraTheme::by_name(n);
                    let kind = if t.is_light() { "light" } else { "dark " };
                    println!("  - {:<18} [{}]", n, kind);
                }
                return Ok(());
            }
            let t = kora_theme::palette::KoraTheme::resolve(&name, &paths.themes_dir(), false, 92, false);
            let mode = if t.is_light() {
                ThemeMode::Light
            } else {
                ThemeMode::Dark
            };
            let _ = kora_theme::bridge::apply_third_party_bridge(&paths.home_dir, &t);
            let _ = KoraBusClient::new(paths.bus_socket(), "kora-ctl").send(
                BusMessage::AppearanceSync {
                    theme: mode,
                    theme_name: t.name.clone(),
                    lang: kora_theme::i18n::Lang::En,
                    accent_start: t.accent_start,
                    accent_end: t.accent_end,
                },
            );
            println!("Applied theme '{}' across Kora IPC & GTK4/Qt bridge.", t.name);
            Ok(())
        }
        Commands::Settings => {
            println!("Kora Configuration Files:");
            println!("  bar.toml:      {}", paths.bar_config().display());
            println!("  shell.toml:    {}", paths.shell_config().display());
            println!("  hosts.toml:    {}", paths.hosts_config().display());
            println!("  ai.toml:       {}", paths.ai_config().display());
            println!("  widgets.toml:  {}", paths.widgets_config().display());
            println!("  vault.enc:     {}", paths.vault_file().display());
            Ok(())
        }
    }
}
