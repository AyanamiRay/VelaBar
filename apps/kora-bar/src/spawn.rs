//! Decoupled desktop application launching via `systemd-run --user --scope --slice=app.slice`.
//!
//! Ensures launched browsers/IDEs NEVER inherit `kora-bar.service`'s cgroup or memory limits
//! and survive a `KoraBar` restart untouched.

use std::process::{Command, Stdio};

use anyhow::{Context, Result};

/// Spawn an external user application inside its own transient `app.slice` systemd scope
/// (falling back to a detached background process when `systemd --user` is absent, e.g. WSL/CI).
pub fn spawn_decoupled_app(program: &str, args: &[String]) -> Result<()> {
    let systemd_attempt = Command::new("systemd-run")
        .arg("--user")
        .arg("--scope")
        .arg("--slice=app.slice")
        .arg("--")
        .arg(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    if systemd_attempt.is_ok() {
        return Ok(());
    }

    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("spawning application '{program}'"))?;
    Ok(())
}
