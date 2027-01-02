//! `kora-lock` (`klk`) CLI, live `ext_session_lock_v1` locker, and `logind` sleep inhibitor daemon.


use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_ipc::KoraBusClient;
use crate::logind::{acquire_logind_sleep_inhibitor, KoraLockWaylandApp};
use crate::SessionLockMachine;
use kora_theme::paths::KoraPaths;
use kora_wl::probe_wayland_capabilities;

#[derive(Debug, Parser)]
#[command(
    name = "kora-lock",
    about = "KoraLock — Pure-Wayland ext_session_lock_v1 locker with PrepareForSleep race protection",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Lock the current Wayland session via `ext_session_lock_v1` and broadcast `VaultLockAll`.
    Lock,
    /// Run the background idle/sleep-inhibitor watcher (`0 Hz` idle, `OOMScoreAdjust=-900`).
    Daemon {
        #[arg(long)]
        smoke_secs: Option<u64>,
    },
    /// Diagnose `ext_session_lock_v1`, `logind` inhibitor, and `unix_chkpwd` readiness.
    Doctor,
}

pub fn run_cli() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    let paths = KoraPaths::discover()?;
    let bus = KoraBusClient::new(paths.bus_socket(), "kora-lock");

    match cli.command.unwrap_or(Commands::Doctor) {
        Commands::Lock => {
            if std::env::var_os("WAYLAND_DISPLAY").is_some()
                && probe_wayland_capabilities().is_ok_and(|c| c.supports_session_lock())
            {
                let app = KoraLockWaylandApp::new(&paths);
                return kora_wl::run_wayland_app(KoraLockWaylandApp::surface_role(), app, None);
            }
            let mut m = SessionLockMachine::new();
            m.begin_lock(&["primary".into()], Some(&bus));
            println!(
                "KoraLock initiated (phase={:?}, sleep_inhibitor_held={})",
                m.phase(),
                m.is_sleep_inhibitor_held()
            );
            Ok(())
        }
        Commands::Daemon { smoke_secs } => {
            let running = Arc::new(AtomicBool::new(true));
            let stop = Arc::new((Mutex::new(false), Condvar::new()));
            let r = Arc::clone(&running);
            let stop_cb = Arc::clone(&stop);
            let _ = ctrlc::set_handler(move || {
                r.store(false, Ordering::SeqCst);
                let (lock, cvar) = &*stop_cb;
                if let Ok(mut g) = lock.lock() {
                    *g = true;
                    cvar.notify_all();
                }
            });
            crate::logind::spawn_logind_sleep_watcher(paths.clone(), Arc::clone(&running));
            let (lock, cvar) = &*stop;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            let started = Instant::now();
            while !*stopped {
                if let Some(secs) = smoke_secs {
                    let rem = Duration::from_secs(secs).saturating_sub(started.elapsed());
                    if rem.is_zero() {
                        running.store(false, Ordering::SeqCst);
                        break;
                    }
                    let (g, _) = cvar.wait_timeout(stopped, rem).unwrap_or_else(|e| e.into_inner());
                    stopped = g;
                } else {
                    stopped = cvar.wait(stopped).unwrap_or_else(|e| e.into_inner());
                }
            }
            running.store(false, Ordering::SeqCst);
            Ok(())
        }
        Commands::Doctor => {
            println!("KoraLock v{}", env!("CARGO_PKG_VERSION"));
            let has_helper = ["/sbin/unix_chkpwd", "/usr/sbin/unix_chkpwd"]
                .iter()
                .find(|p| std::path::Path::new(p).is_file());
            println!("  unix_chkpwd: {:?}", has_helper);
            println!(
                "  logind_inh:  {}",
                if acquire_logind_sleep_inhibitor().is_ok() {
                    "OK"
                } else {
                    "UNAVAILABLE (non-systemd/headless)"
                }
            );
            match probe_wayland_capabilities() {
                Ok(c) => println!(
                    "  wayland:     ext_session_lock_v1=v{}, ext_idle_notify_v1=v{}",
                    c.ext_session_lock_v, c.ext_idle_notify_v
                ),
                Err(e) => println!("  wayland:     UNAVAILABLE ({e})"),
            }
            Ok(())
        }
    }
}
