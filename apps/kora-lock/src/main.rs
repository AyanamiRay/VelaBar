//! `kora-lock` (`klk`) CLI entrypoint.

#![forbid(unsafe_code)]

use anyhow::Result;
use clap::{Parser, Subcommand};
use kora_ipc::KoraBusClient;
use kora_lock::SessionLockMachine;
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
    /// Lock the current Wayland session and broadcast VaultLockAll.
    Lock,
    /// Diagnose ext_session_lock_v1 & unix_chkpwd readiness.
    Doctor,
}

fn main() -> Result<()> {
    kora_sys::disable_core_dumps();
    let cli = Cli::parse();
    let bus = KoraBusClient::default_for("kora-lock");
    match cli.command.unwrap_or(Commands::Doctor) {
        Commands::Lock => {
            let mut m = SessionLockMachine::new();
            m.begin_lock(&["primary".into()], Some(&bus));
            println!(
                "KoraLock initiated (phase={:?}, sleep_inhibitor_held={})",
                m.phase(),
                m.is_sleep_inhibitor_held()
            );
            Ok(())
        }
        Commands::Doctor => {
            println!("KoraLock v{}", env!("CARGO_PKG_VERSION"));
            let has_helper = ["/sbin/unix_chkpwd", "/usr/sbin/unix_chkpwd"]
                .iter()
                .find(|p| std::path::Path::new(p).is_file());
            println!("  unix_chkpwd: {:?}", has_helper);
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
