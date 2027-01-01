//! Kernel-enforced single-instance lock for `smooth-panel`.
//!
//! Modeled directly on `SmooAI/smooth`'s `single_instance.rs`:
//! Uses advisory file locking (`std::fs::File::try_lock`), which the Linux kernel
//! automatically releases if the process crashes or the machine loses power —
//! completely eliminating stale-PID lockouts.

use std::fs::{File, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Exclusive lock held for the lifetime of the panel or supervisor process.
#[derive(Debug)]
pub struct InstanceLock {
    _file: Option<File>,
    path: PathBuf,
}

impl InstanceLock {
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// True when `SMOOTH_PANEL_ALLOW_SECOND` explicitly opts out of single-instance checks
/// (for side-by-side development or testing).
#[must_use]
pub fn allow_second() -> bool {
    std::env::var("SMOOTH_PANEL_ALLOW_SECOND").is_ok_and(|v| !v.is_empty() && v != "0")
}

/// Outcome of trying to acquire an exclusive lock.
#[derive(Debug)]
pub enum LockOutcome {
    Acquired(InstanceLock),
    AlreadyRunning { existing_pid: Option<u32> },
}

/// Attempt to exclusively lock `lock_path`.
/// Never deletes an active lock file; writes our PID into the file once acquired.
pub fn try_acquire(lock_path: &Path) -> Result<LockOutcome> {
    if allow_second() {
        return Ok(LockOutcome::Acquired(InstanceLock {
            _file: None,
            path: lock_path.to_path_buf(),
        }));
    }

    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }

    let mut file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .with_context(|| format!("opening {}", lock_path.display()))?;

    match file.try_lock() {
        Ok(()) => {
            let _ = file.set_len(0);
            let _ = writeln!(file, "{}", std::process::id());
            let _ = file.flush();
            Ok(LockOutcome::Acquired(InstanceLock {
                _file: Some(file),
                path: lock_path.to_path_buf(),
            }))
        }
        Err(TryLockError::WouldBlock) => {
            let existing_pid = std::fs::read_to_string(lock_path)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok());
            Ok(LockOutcome::AlreadyRunning { existing_pid })
        }
        Err(TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("locking {}", lock_path.display()))
        }
    }
}

/// Check without taking permanent ownership whether `lock_path` is currently held.
#[must_use]
pub fn is_locked(lock_path: &Path) -> Option<u32> {
    let file = File::options().read(true).write(true).open(lock_path).ok()?;
    match file.try_lock() {
        Ok(()) => None, // Nobody holds it; drop releases immediately
        Err(TryLockError::WouldBlock) => std::fs::read_to_string(lock_path)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .or(Some(0)),
        Err(TryLockError::Error(_)) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_lock_blocks_second_acquire_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("panel.lock");

        let first = match try_acquire(&lock_path).unwrap() {
            LockOutcome::Acquired(l) => l,
            LockOutcome::AlreadyRunning { .. } => panic!("first acquire should succeed"),
        };
        assert!(is_locked(&lock_path).is_some());

        match try_acquire(&lock_path).unwrap() {
            LockOutcome::AlreadyRunning { existing_pid } => {
                assert_eq!(existing_pid, Some(std::process::id()));
            }
            LockOutcome::Acquired(_) => panic!("second acquire should be blocked"),
        }

        drop(first);
        assert!(is_locked(&lock_path).is_none());
        assert!(matches!(
            try_acquire(&lock_path).unwrap(),
            LockOutcome::Acquired(_)
        ));
    }
}
