//! Resilient X11 display discovery and boot-time readiness waiting.
//!
//! Eliminates the #1 Linux GUI autostart bug: starting a taskbar a few hundred
//! milliseconds before Xorg finishes creating `/tmp/.X11-unix/X0` or before
//! `systemd --user` imports `DISPLAY` and `XAUTHORITY`.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use x11rb::rust_connection::RustConnection;

/// Discover candidate `DISPLAY` values from environment or `/tmp/.X11-unix/X*`.
#[must_use]
pub fn discover_display_candidates() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(d) = std::env::var("DISPLAY") {
        let trimmed = d.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    if let Ok(entries) = std::fs::read_dir("/tmp/.X11-unix") {
        let mut nums: Vec<u32> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                name.strip_prefix('X')?.parse::<u32>().ok()
            })
            .collect();
        nums.sort_unstable();
        for n in nums {
            let cand = format!(":{n}");
            if !out.contains(&cand) {
                out.push(cand);
            }
        }
    }
    if out.is_empty() {
        out.push(":0".to_string());
    }
    out
}

/// Ensure `XAUTHORITY` points to a readable authority file if unset (common under systemd --user).
pub fn ensure_xauthority() {
    if std::env::var_os("XAUTHORITY").is_some_and(|v| !v.is_empty() && Path::new(&v).is_file()) {
        return;
    }
    if let Some(home) = std::env::var_os("HOME") {
        let cand = Path::new(&home).join(".Xauthority");
        if cand.is_file() {
            // Only read by x11rb during connect; safe single-threaded pre-connect helper.
            // Note: env::set_var is safe in edition 2021.
            std::env::set_var("XAUTHORITY", cand);
            return;
        }
    }
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        let gdm = Path::new(&runtime).join("gdm/Xauthority");
        if gdm.is_file() {
            std::env::set_var("XAUTHORITY", gdm);
        }
    }
}

/// Connect to X11, optionally waiting up to `wait_timeout` for the display server to come up.
/// Returns `(connection, screen_num, resolved_display_name)`.
pub fn connect_with_wait(wait_timeout: Duration) -> Result<(RustConnection, usize, String)> {
    let deadline = Instant::now() + wait_timeout;
    let mut last_err = String::from("no DISPLAY available");
    let mut delay = Duration::from_millis(150);

    loop {
        ensure_xauthority();
        for disp in discover_display_candidates() {
            match RustConnection::connect(Some(&disp)) {
                Ok((conn, screen)) => {
                    if std::env::var_os("DISPLAY").is_none() {
                        std::env::set_var("DISPLAY", &disp);
                    }
                    return Ok((conn, screen, disp));
                }
                Err(e) => {
                    last_err = format!("DISPLAY={disp}: {e}");
                }
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "could not connect to X11 display within {}s ({last_err}). \
                 Check that an X11 session is active (`echo $DISPLAY`) or run `sp doctor`.",
                wait_timeout.as_secs()
            );
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_millis(1000));
    }
}

/// Fast non-waiting check whether the X11 display server is still reachable.
/// Used by the supervisor to distinguish a mid-session crash from a clean session logout.
#[must_use]
pub fn is_display_reachable() -> bool {
    ensure_xauthority();
    for disp in discover_display_candidates() {
        if RustConnection::connect(Some(&disp)).is_ok() {
            return true;
        }
    }
    false
}
