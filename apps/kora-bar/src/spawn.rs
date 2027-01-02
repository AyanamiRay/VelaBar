//! Decoupled desktop application launching via `systemd-run --user --scope --slice=app.slice`
//! with live `systemd --user` socket probing and background child reaping (0 zombies!).

use std::path::Path;
use std::process::{Child, Command, Stdio};

use anyhow::{Context, Result};

fn is_user_systemd_active() -> bool {
    std::env::var_os("XDG_RUNTIME_DIR")
        .is_some_and(|dir| Path::new(&dir).join("systemd/private").exists())
}

fn reap_in_background(mut child: Child) {
    let _ = std::thread::Builder::new()
        .name("kora-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
}

/// Spawn an external user application inside its own transient `app.slice` systemd scope
/// when `systemd --user` is active, falling back cleanly to a direct detached process on
/// WSL / containers / non-systemd systems, and always reaping the immediate `Child`!
pub fn spawn_decoupled_app(program: &str, args: &[String]) -> Result<()> {
    if is_user_systemd_active() {
        if let Ok(child) = Command::new("systemd-run")
            .arg("--user")
            .arg("--scope")
            .arg("--slice=app.slice")
            .arg("--")
            .arg(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            reap_in_background(child);
            return Ok(());
        }
    }

    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("spawning application '{program}'"))?;
    reap_in_background(child);
    Ok(())
}
