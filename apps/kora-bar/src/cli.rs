//! `kora-bar` (`kbar`) CLI and pure-Wayland desktop bar daemon entrypoint.


use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{Local, Timelike};
use clap::{Parser, Subcommand};
use crate::config::{BarConfig, WidgetsFile};
use crate::layout::BarDisplayModel;
use crate::render::render_bar_if_dirty;
use crate::spawn::spawn_decoupled_app;
use crate::telemetry::{sample_top_processes, TelemetrySampler};
use kora_draw::canvas::CornerMaskTable;
use kora_draw::font_cache::MappedFontSet;
use kora_draw::glyph_atlas::GlyphAtlas;
use kora_ipc::{BusMessage, KoraBusClient, KoraBusHub};
use kora_theme::i18n::{tr, Lang, MsgKey};
use kora_theme::lunar;
use kora_theme::palette::{KoraTheme, ThemeMode};
use kora_theme::paths::KoraPaths;
use kora_wl::{probe_wayland_capabilities, ShmBufferSlot};

#[derive(Debug, Parser)]
#[command(
    name = "kora-bar",
    about = "KoraBar — Pure-Wayland desktop bar for KDE Plasma 6, Hyprland, and Sway",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the KoraBar daemon loop (connects to Wayland + Kora IPC Bus).
    Run {
        /// Run in headless smoke-test mode for N seconds then exit cleanly.
        #[arg(long)]
        smoke_secs: Option<u64>,
    },
    /// Show current Wayland capabilities, telemetry, and IPC bus status.
    Status,
    /// Diagnose Wayland protocol support, fonts, and desktop integration.
    Doctor,
    /// Evaluate configured custom `widgets.toml` commands inside the 5s PGID sandbox.
    Widgets,
    /// Switch theme mode (`dark`, `light`, `auto`) and broadcast via IPC.
    Theme { mode: String },
    /// Switch UI language (`en`, `zh`) and broadcast via IPC.
    Lang { code: String },
    /// Show on-demand Top 5 memory-consuming processes.
    Top,
    /// Launch an external desktop app decoupled into `app.slice`.
    Launch {
        program: String,
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
}

pub fn run_cli() -> Result<()> {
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
    let bar_cfg_path = paths.bar_config();
    let mut cfg = BarConfig::load_or_default(&bar_cfg_path);

    match cli.command.unwrap_or(Commands::Run { smoke_secs: None }) {
        Commands::Run { smoke_secs } => run_bar_loop(&paths, &cfg, smoke_secs),
        Commands::Status => {
            let mut sampler = TelemetrySampler::new();
            let t = sampler.sample();
            println!(
                "KoraBar ({}) v{} | style={:?} theme={:?} lang={:?}",
                tr(cfg.lang, MsgKey::SystemMonitor),
                env!("CARGO_PKG_VERSION"),
                cfg.style,
                cfg.theme,
                cfg.lang
            );
            println!(
                "CPU: {}% | RAM: {}% ({}/{} MiB) | Battery: {:?} | Removable: {:?}",
                t.cpu_percent,
                t.mem_percent,
                t.mem_used_mib,
                t.mem_total_mib,
                t.battery_percent,
                t.removable_drives
            );
            match KoraBusClient::default_for("kora-bar").send(BusMessage::Ping) {
                Ok(env) => println!("IPC Bus: ONLINE ({:?})", env.message),
                Err(_) => println!("IPC Bus: OFFLINE (standalone mode)"),
            }
            Ok(())
        }
        Commands::Doctor => {
            println!("KoraBar Doctor");
            println!("  config_dir:  {}", paths.config_dir.display());
            println!("  cache_dir:   {}", paths.cache_dir.display());
            println!("  runtime_dir: {}", paths.runtime_dir.display());
            match probe_wayland_capabilities() {
                Ok(caps) => {
                    println!("  wayland:     OK ({:?}, outputs={})", caps.detected_kind(), caps.outputs);
                    println!("  layer_shell: v{}", caps.layer_shell_v);
                    println!("  plasma_win:  v{} (clamped v{})", caps.plasma_window_management_v, caps.clamped_plasma_window_version());
                    println!("  kwin_blur:   v{}", caps.kwin_blur_v);
                    println!("  frac_scale:  v{}", caps.fractional_scale_v);
                    println!("  session_lk:  v{}", caps.ext_session_lock_v);
                }
                Err(err) => println!("  wayland:     UNAVAILABLE ({err})"),
            }
            let fonts = MappedFontSet::load_or_discover(&paths.font_cache_file(), &cfg.font_family);
            println!("  fonts_mmap:  {} mapped faces", fonts.loaded_count());
            Ok(())
        }
        Commands::Widgets => {
            let wf = WidgetsFile::load_or_default(&paths.widgets_config());
            if wf.widgets.is_empty() {
                println!("No custom widgets defined in widgets.toml.");
            } else {
                for w in &wf.widgets {
                    let out = WidgetsFile::evaluate_widget(w);
                    println!("[{}] {} (timeout={})", out.id, out.text, out.timed_out);
                }
            }
            Ok(())
        }
        Commands::Theme { mode } => {
            if mode.eq_ignore_ascii_case("list") {
                println!("Available built-in Kora themes ({}):", kora_theme::palette::BUILTIN_THEMES.len());
                for name in kora_theme::palette::BUILTIN_THEMES {
                    let t = KoraTheme::by_name(name);
                    let kind = if t.is_light() { "light" } else { "dark " };
                    println!("  - {:<18} [{}]", name, kind);
                }
                return Ok(());
            }
            let resolved = match mode.to_ascii_lowercase().as_str() {
                "light" => {
                    cfg.theme = ThemeMode::Light;
                    cfg.theme_name = "kora-light".into();
                    KoraTheme::kora_light()
                }
                "auto" => {
                    cfg.theme = ThemeMode::Auto;
                    cfg.theme_name = "auto".into();
                    KoraTheme::kora_dark()
                }
                "dark" => {
                    cfg.theme = ThemeMode::Dark;
                    cfg.theme_name = "kora-dark".into();
                    KoraTheme::kora_dark()
                }
                named => {
                    let t = KoraTheme::resolve(named, &paths.themes_dir(), false, 92, false);
                    cfg.theme = if t.is_light() {
                        ThemeMode::Light
                    } else {
                        ThemeMode::Dark
                    };
                    cfg.theme_name = t.name.clone();
                    t
                }
            };
            cfg.save(&bar_cfg_path)?;
            let _ = kora_theme::bridge::apply_third_party_bridge(&paths.home_dir, &resolved);
            let _ = KoraBusClient::default_for("kora-bar").send(BusMessage::AppearanceSync {
                theme: cfg.theme,
                theme_name: resolved.name.clone(),
                lang: cfg.lang,
                accent_start: resolved.accent_start,
                accent_end: resolved.accent_end,
            });
            println!("Theme set to '{}' ({:?})", resolved.name, cfg.theme);
            Ok(())
        }
        Commands::Lang { code } => {
            cfg.lang = Lang::parse(&code);
            cfg.save(&bar_cfg_path)?;
            let tokens = KoraTheme::for_mode(cfg.theme);
            let _ = KoraBusClient::default_for("kora-bar").send(BusMessage::AppearanceSync {
                theme: cfg.theme,
                theme_name: cfg.theme_name.clone(),
                lang: cfg.lang,
                accent_start: tokens.accent_start,
                accent_end: tokens.accent_end,
            });
            println!("Language set to {:?}", cfg.lang);
            Ok(())
        }
        Commands::Top => {
            for p in sample_top_processes(5) {
                println!("{:>6}  {:>6} MiB  {}", p.pid, p.rss_mib, p.name);
            }
            Ok(())
        }
        Commands::Launch { program, args } => spawn_decoupled_app(&program, &args),
    }
}

fn run_bar_loop(paths: &KoraPaths, cfg: &BarConfig, smoke_secs: Option<u64>) -> Result<()> {
    // Prefer real live Wayland layer-shell runtime when WAYLAND_DISPLAY is live
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let app = crate::wayland_app::KoraBarWaylandApp::new(paths, cfg.clone());
        let role = app.surface_role();
        let max_rt = smoke_secs.map(Duration::from_secs);
        if let Ok(()) = kora_wl::run_wayland_app(role, app, max_rt) {
            return Ok(());
        }
    }

    let running = Arc::new(AtomicBool::new(true));
    let r = Arc::clone(&running);
    let _ = ctrlc::set_handler(move || {
        r.store(false, Ordering::SeqCst);
    });

    // Standalone hub ownership fallback if `kora-daemon` is not running yet
    let fallback_hub = KoraBusHub::bind(paths.bus_socket()).ok();
    if fallback_hub.is_some() {
        tracing::info!(
            socket = %paths.bus_socket().display(),
            "KoraBar hosting fallback Kora IPC bus"
        );
    }

    if let Ok(caps) = probe_wayland_capabilities() {
        tracing::info!(
            compositor = ?caps.detected_kind(),
            layer_shell = caps.layer_shell_v,
            plasma_win = caps.clamped_plasma_window_version(),
            "connected to Wayland display"
        );
    }

    let fonts = MappedFontSet::load_or_discover(&paths.font_cache_file(), &cfg.font_family);
    let mut atlas = GlyphAtlas::new(fonts);
    let corners = CornerMaskTable::new();
    let mut slot = ShmBufferSlot::new();
    let mut sampler = TelemetrySampler::new();
    let tokens = KoraTheme::for_mode(cfg.theme);

    let mut last_hash = None;
    let started = Instant::now();

    while running.load(Ordering::SeqCst) {
        if let Some(hub) = &fallback_hub {
            let (_msgs, stop) = hub.poll_once();
            if stop {
                break;
            }
        }

        let now = Local::now();
        let clock_label = format!("{:02}:{:02}", now.hour(), now.minute());
        let lunar_label = cfg
            .show_lunar
            .then(|| lunar::short_label(now.date_naive()).map(String::from))
            .flatten();
        let t = sampler.sample();

        let model = BarDisplayModel {
            width: 1920,
            height: cfg.height_px as i32,
            workspaces: vec![("1".into(), true), ("2".into(), false), ("3".into(), false)],
            active_window_title: None,
            mpris_title: None,
            shell_progress: None,
            clock_label,
            lunar_label,
            cpu_pct: t.cpu_percent,
            mem_pct: t.mem_percent,
            volume_pct: 65,
            muted: false,
            battery_pct: t.battery_percent,
            screencast_active: fallback_hub
                .as_ref()
                .is_some_and(|h| h.state_snapshot().screencast_active),
            caffeine_active: false,
            dnd_active: false,
            pomodoro_secs_left: None,
            ssh_active_count: 0,
            widget_texts: Vec::new(),
        };

        if let Some(new_hash) =
            render_bar_if_dirty(&mut slot, &corners, &mut atlas, cfg, &tokens, &model, last_hash)
        {
            last_hash = Some(new_hash);
        }

        if let Some(limit) = smoke_secs {
            if started.elapsed() >= Duration::from_secs(limit) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    slot.release_on_hide();
    Ok(())
}
