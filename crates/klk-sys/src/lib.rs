//! Minimal `< 120` LOC isolated authentication boundary for `KoraLock` (`klk`).
//!
//! Invokes Linux's standard setuid `/sbin/unix_chkpwd` (or `/usr/sbin/unix_chkpwd`) over
//! an anonymous stdin pipe — keeping zero C `libpam-dev` link dependencies (`Depends: libc6`),
//! zero `unsafe` FFI crash risk inside the `ext_session_lock_v1` renderer, and immediate
//! `mlock + zeroize` scrubbing of the password buffer.

#![forbid(unsafe_code)]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use zeroize::Zeroize;

/// Outcome of verifying the current user's desktop unlock password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthOutcome {
    Authenticated,
    Rejected,
    HelperUnavailable(String),
}

/// Verify `password` for `username` using Linux's `unix_chkpwd` helper (requires `kora-lock`
/// systemd service to exempt `NoNewPrivileges=yes` so `unix_chkpwd` can read `/etc/shadow`).
/// Scrubs `password` in place via `zeroize` before returning.
pub fn verify_user_password(username: &str, password: &mut String) -> AuthOutcome {
    let _locked = kora_sys::lock_secret_memory(password.as_bytes());
    let outcome = run_chkpwd(username, password.as_bytes());
    kora_sys::unlock_secret_memory(password.as_bytes());
    password.zeroize();
    outcome
}

fn run_chkpwd(username: &str, pass_bytes: &[u8]) -> AuthOutcome {
    let helper = [
        "/sbin/unix_chkpwd",
        "/usr/sbin/unix_chkpwd",
        "/usr/lib/unix_chkpwd",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_file());

    let Some(bin) = helper else {
        return AuthOutcome::HelperUnavailable("unix_chkpwd helper not found on host".into());
    };

    let Ok(mut child) = Command::new(bin)
        .args([username, "nullok"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return AuthOutcome::HelperUnavailable(format!("failed to spawn {bin}"));
    };

    if let Some(mut stdin) = child.stdin.take() {
        let mut payload = Vec::with_capacity(pass_bytes.len() + 1);
        payload.extend_from_slice(pass_bytes);
        payload.push(0); // unix_chkpwd reads NUL-terminated password from stdin
        let _ = stdin.write_all(&payload);
        let _ = stdin.flush();
        payload.zeroize();
    }

    match child.wait() {
        Ok(status) if status.success() => AuthOutcome::Authenticated,
        Ok(_) => AuthOutcome::Rejected,
        Err(e) => AuthOutcome::HelperUnavailable(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_password_always_zeroizes_buffer() {
        let mut pw = String::from("temporary-secret-12345");
        let _ = verify_user_password("nonexistent_kora_user_xyz", &mut pw);
        assert!(pw.is_empty());
    }
}
