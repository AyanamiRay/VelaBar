//! Size-rotated log files (`.1`..`.3`) so long-running desktop daemons never fill disk.
//!
//! Inspired by `SmooAI/smooth`'s `daemonlog.ts` / `logfile.rs`.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::Local;

const DEFAULT_MAX_BYTES: u64 = 5 * 1024 * 1024; // 5 MiB
const DEFAULT_BACKUPS: usize = 3;

#[derive(Debug)]
pub struct RotatingLog {
    path: PathBuf,
    max_bytes: u64,
    backups: usize,
}

impl RotatingLog {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            max_bytes: DEFAULT_MAX_BYTES,
            backups: DEFAULT_BACKUPS,
        }
    }

    #[must_use]
    pub fn with_limits(path: PathBuf, max_bytes: u64, backups: usize) -> Self {
        Self {
            path,
            max_bytes,
            backups,
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Rotate if the current file exceeds `max_bytes`.
    pub fn rotate_if_needed(&self) -> Result<()> {
        let Ok(meta) = std::fs::metadata(&self.path) else {
            return Ok(());
        };
        if meta.len() < self.max_bytes {
            return Ok(());
        }
        for i in (1..self.backups).rev() {
            let src = backup_path(&self.path, i);
            let dst = backup_path(&self.path, i + 1);
            if src.exists() {
                let _ = std::fs::rename(&src, &dst);
            }
        }
        if self.backups >= 1 {
            let _ = std::fs::rename(&self.path, backup_path(&self.path, 1));
        } else {
            let _ = std::fs::remove_file(&self.path);
        }
        Ok(())
    }

    /// Append one timestamped line, rotating when needed.
    pub fn append_line(&self, component: &str, message: &str) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let _ = self.rotate_if_needed();
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("opening log {}", self.path.display()))?;
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
        writeln!(f, "[{ts}] [{component}] {message}")?;
        Ok(())
    }

    /// Open the log file for child process stdout/stderr redirection (rotating first).
    pub fn open_for_redirect(&self) -> Result<File> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let _ = self.rotate_if_needed();
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("opening log {}", self.path.display()))
    }
}

fn backup_path(base: &Path, idx: usize) -> PathBuf {
    let mut s = base.as_os_str().to_os_string();
    s.push(format!(".{idx}"));
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_when_exceeding_max_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("panel.log");
        let log = RotatingLog::with_limits(p.clone(), 40, 2);
        log.append_line("test", "first line that is definitely longer than forty bytes")
            .unwrap();
        log.append_line("test", "second line triggers rotation").unwrap();
        assert!(p.is_file());
        assert!(backup_path(&p, 1).is_file());
    }
}
