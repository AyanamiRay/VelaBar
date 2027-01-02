//! `kora-shell` (`kshell`) — Pure-Wayland terminal emulator & SSH/SFTP workbench CLI.

#![forbid(unsafe_code)]

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use kora_ipc::{BusMessage, KoraBusClient};
use kora_shell::guards::{inspect_paste_payload, inspect_prod_cursor_line};
use kora_shell::layout::SessionStore;
use kora_ssh::integration::{remote_shell_integration_snippet, ShellKind};
use kora_ssh::{check_local_port_available, HostCatalog};
use kora_theme::paths::KoraPaths;
use kora_wl::probe_wayland_capabilities;

#[derive(Debug, Parser)]
#[command(
    name = "kora-shell",
    about = "KoraShell — Pure-Wayland native terminal emulator & SSH/SFTP workbench",
    version
)]
struct Cli {
    /// Run as an isolated standalone process instead of joining the single-instance daemon.
    #[arg(long, global = true)]
    standalone: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Open a new KoraShell window or tab.
    New {
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Toggle or open the Quake-style dropdown terminal (`zwlr_layer_shell_v1` + GNOME fallback).
    Quake {
        #[arg(default_value = "toggle")]
        action: String,
    },
    /// Connect to a configured SSH host from `hosts.toml` using managed `ControlMaster`.
    Ssh {
        #[arg(long)]
        gui: bool,
        host: String,
    },
    /// List configured SSH hosts and publish them to the Kora IPC bus.
    Hosts,
    /// Import hosts from `~/.ssh/config` into `~/.config/kora/hosts.toml`.
    ImportSshConfig {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Batch-execute a command across all hosts matching `--tag` (excludes `prod_danger` by default).
    Exec {
        #[arg(long)]
        tag: String,
        #[arg(long)]
        allow_danger: bool,
        #[arg(long)]
        dry_run: bool,
        command: String,
    },
    /// Print passive-only OSC 7 / OSC 133 remote shell integration snippet (`bash`, `zsh`, `fish`).
    InstallIntegration {
        #[arg(default_value = "bash")]
        shell: String,
    },
    /// Generate a new Ed25519 SSH key pair in `~/.ssh/`.
    KeyGen {
        #[arg(long, default_value = "id_ed25519_kora")]
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Inspect saved `sessions.toml` workspace snapshots.
    Sessions,
    /// Check paste or command safety using KoraShell's Smart Paste & Prod guards.
    CheckGuard {
        #[arg(long)]
        prod: bool,
        text: String,
    },
    /// Diagnose Wayland, PTY, and SSH ControlMaster readiness.
    Doctor,
}

fn main() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    let paths = KoraPaths::discover()?;
    let _ = paths.ensure_dirs();
    let catalog = HostCatalog::load_or_default(&paths.hosts_config());

    match cli.command.unwrap_or(Commands::New { cwd: None }) {
        Commands::New { cwd } => {
            let dir = cwd
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| paths.home_dir.clone());
            #[cfg(target_os = "linux")]
            if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                if let Ok(sess) = kora_shell::pty_session::PtyTerminalSession::spawn_local_shell(
                    "pane-1",
                    100,
                    30,
                    Some(&dir),
                    None,
                ) {
                    let app = kora_shell::wayland_app::KoraShellWaylandApp::new(&paths, sess);
                    let role = kora_shell::wayland_app::KoraShellWaylandApp::toplevel_role();
                    if kora_wl::run_wayland_app(role, app, None).is_ok() {
                        return Ok(());
                    }
                }
            }
            println!(
                "KoraShell v{} ready (mode={}, cwd={})",
                env!("CARGO_PKG_VERSION"),
                if cli.standalone {
                    "standalone"
                } else {
                    "single-instance"
                },
                dir.display()
            );
            Ok(())
        }
        Commands::Quake { action } => {
            let bus = KoraBusClient::new(paths.bus_socket(), "kora-shell");
            let supports_layer = probe_wayland_capabilities()
                .map(|c| c.supports_layer_shell())
                .unwrap_or(false);
            if action == "toggle" && bus.socket_exists() {
                let _ = bus.send(BusMessage::QuakeToggle);
                println!(
                    "Quake toggle dispatched (surface={})",
                    if supports_layer {
                        "zwlr_layer_shell_v1"
                    } else {
                        "xdg_toplevel-fallback"
                    }
                );
                return Ok(());
            }
            #[cfg(target_os = "linux")]
            if (action == "open" || action == "toggle")
                && std::env::var_os("WAYLAND_DISPLAY").is_some()
            {
                if let Ok(sess) = kora_shell::pty_session::PtyTerminalSession::spawn_local_shell(
                    "quake-1",
                    110,
                    22,
                    Some(&paths.home_dir),
                    None,
                ) {
                    let app =
                        kora_shell::wayland_app::KoraShellWaylandApp::new_with_mode(&paths, sess, true);
                    let role = if supports_layer {
                        kora_shell::wayland_app::KoraShellWaylandApp::quake_role()
                    } else {
                        kora_shell::wayland_app::KoraShellWaylandApp::toplevel_role()
                    };
                    if kora_wl::run_wayland_app(role, app, None).is_ok() {
                        return Ok(());
                    }
                }
            }
            println!(
                "Quake {} ready (surface={})",
                action,
                if supports_layer {
                    "zwlr_layer_shell_v1"
                } else {
                    "xdg_toplevel-fallback"
                }
            );
            Ok(())
        }
        Commands::Ssh { gui, host } => {
            let Some(entry) = catalog.find(&host) else {
                bail!("SSH host '{host}' not found in {}", paths.hosts_config().display());
            };
            if let Some(socks) = entry.dynamic_socks_port {
                if !check_local_port_available(socks) {
                    bail!("local SOCKS port 127.0.0.1:{socks} is already in use");
                }
            }
            let args = entry.build_controlmaster_args(&paths.ssh_mux_pattern());
            #[cfg(target_os = "linux")]
            if (gui || !std::io::stdin().is_terminal())
                && std::env::var_os("WAYLAND_DISPLAY").is_some()
            {
                if let Ok(sess) = kora_shell::pty_session::PtyTerminalSession::spawn_local_shell(
                    format!("ssh-{}", entry.name),
                    100,
                    30,
                    None,
                    Some(("ssh", &args)),
                ) {
                    let sess = sess.with_prod_danger(entry.prod_danger);
                    let app = kora_shell::wayland_app::KoraShellWaylandApp::new(&paths, sess);
                    let role = kora_shell::wayland_app::KoraShellWaylandApp::toplevel_role();
                    return kora_wl::run_wayland_app(role, app, None);
                }
            }
            println!("Connecting to {} via managed ssh {:?}", entry.name, args);
            let status = Command::new("ssh")
                .args(&args)
                .status()
                .context("launching OpenSSH client")?;
            if !status.success() {
                bail!("ssh exited with status {status}");
            }
            Ok(())
        }
        Commands::Hosts => {
            let summaries: Vec<_> = catalog.hosts.iter().map(|h| h.to_summary()).collect();
            let _ = KoraBusClient::new(paths.bus_socket(), "kora-shell")
                .send_fire_and_forget(BusMessage::HostList { hosts: summaries });
            if catalog.hosts.is_empty() {
                println!(
                    "No hosts configured in {}. Run `kora-shell import-ssh-config` to import.",
                    paths.hosts_config().display()
                );
            } else {
                for h in &catalog.hosts {
                    let badge = if h.prod_danger { " [PROD-DANGER]" } else { "" };
                    println!("{:<20} {}@{}:{}{}", h.name, h.user, h.address, h.port, badge);
                }
            }
            Ok(())
        }
        Commands::ImportSshConfig { path } => {
            let src = path.unwrap_or_else(|| paths.home_dir.join(".ssh/config"));
            let raw = std::fs::read_to_string(&src)
                .with_context(|| format!("reading {}", src.display()))?;
            let imported = HostCatalog::import_openssh_config(&raw);
            let mut merged = catalog;
            for h in imported {
                if merged.find(&h.name).is_none() {
                    merged.hosts.push(h);
                }
            }
            merged.save(&paths.hosts_config())?;
            println!(
                "Saved {} hosts into {}",
                merged.hosts.len(),
                paths.hosts_config().display()
            );
            Ok(())
        }
        Commands::Exec {
            tag,
            allow_danger,
            dry_run,
            command,
        } => {
            let targets = catalog.select_by_tag(&tag, allow_danger);
            if targets.is_empty() {
                println!("No eligible hosts matched tag '{tag}' (allow_danger={allow_danger}).");
                return Ok(());
            }
            let mut failures = 0usize;
            for h in targets {
                if dry_run {
                    println!("[{}] (dry-run) would execute: {}", h.name, command);
                    continue;
                }
                let mut args = h.build_controlmaster_args(&paths.ssh_mux_pattern());
                args.push("--".into());
                args.push(command.clone());
                println!("[{}] executing: {}", h.name, command);
                match Command::new("ssh").args(&args).status() {
                    Ok(st) if st.success() => {}
                    Ok(st) => {
                        eprintln!("[{}] failed with {st}", h.name);
                        failures += 1;
                    }
                    Err(err) => {
                        eprintln!("[{}] ssh invocation error: {err}", h.name);
                        failures += 1;
                    }
                }
            }
            if failures > 0 {
                bail!("batch exec failed on {failures} host(s)");
            }
            Ok(())
        }
        Commands::InstallIntegration { shell } => {
            let kind = match shell.to_ascii_lowercase().as_str() {
                "zsh" => ShellKind::Zsh,
                "fish" => ShellKind::Fish,
                _ => ShellKind::Bash,
            };
            print!("{}", remote_shell_integration_snippet(kind));
            Ok(())
        }
        Commands::KeyGen { name, dry_run } => {
            let ssh_dir = paths.home_dir.join(".ssh");
            let target = ssh_dir.join(name);
            if dry_run {
                println!(
                    "Dry-run: ssh-keygen -t ed25519 -a 64 -f {} -C kora-shell",
                    target.display()
                );
                return Ok(());
            }
            if target.exists() {
                bail!("refusing to overwrite existing SSH key {}", target.display());
            }
            std::fs::create_dir_all(&ssh_dir)
                .with_context(|| format!("creating {}", ssh_dir.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&ssh_dir, std::fs::Permissions::from_mode(0o700));
            }
            let status = Command::new("ssh-keygen")
                .args([
                    "-t",
                    "ed25519",
                    "-a",
                    "64",
                    "-N",
                    "",
                    "-C",
                    "kora-shell",
                    "-f",
                ])
                .arg(&target)
                .status()
                .context("invoking ssh-keygen")?;
            if !status.success() {
                bail!("ssh-keygen exited with {status}");
            }
            println!("Generated Ed25519 SSH key pair at {}", target.display());
            Ok(())
        }
        Commands::Sessions => {
            let store = SessionStore::load_or_default(&paths.sessions_file());
            println!("Saved sessions: {}", store.sessions.len());
            for s in &store.sessions {
                println!("  - {} ({} panes)", s.name, s.panes.len());
            }
            Ok(())
        }
        Commands::CheckGuard { prod, text } => {
            let paste = inspect_paste_payload(&text);
            println!("PasteGuard risks: {:?}", paste.risks);
            if prod {
                println!("ProdGuard match:  {:?}", inspect_prod_cursor_line(&text));
            }
            Ok(())
        }
        Commands::Doctor => {
            println!("KoraShell Doctor");
            println!("  hosts_config: {}", paths.hosts_config().display());
            println!("  edit_tmpfs:   {}", paths.edit_tmpfs_dir().display());
            println!("  ssh_mux:      {}", paths.ssh_mux_pattern().display());
            match probe_wayland_capabilities() {
                Ok(c) => println!(
                    "  wayland:      OK ({:?}, layer_shell=v{})",
                    c.detected_kind(),
                    c.layer_shell_v
                ),
                Err(e) => println!("  wayland:      UNAVAILABLE ({e})"),
            }
            Ok(())
        }
    }
}
