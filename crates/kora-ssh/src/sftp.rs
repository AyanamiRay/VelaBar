//! SFTP security boundary: anti-symlink upload validation, `256–512 KiB` bounded
//! in-flight transfer window, and tmpfs Quick-Edit (`$XDG_RUNTIME_DIR/kora/edit/`, `0600`)
//! with atomic write-back and zero-overwrite shred on close.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use zeroize::Zeroize;

/// Bounded SFTP transfer window (`256 KiB` default, capped at `512 KiB` to prevent OOM).
pub const SFTP_MIN_WINDOW_BYTES: usize = 256 * 1024;
pub const SFTP_MAX_WINDOW_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct SftpTransferWindow {
    pub max_in_flight: usize,
    pub in_flight: usize,
}

impl Default for SftpTransferWindow {
    fn default() -> Self {
        Self {
            max_in_flight: SFTP_MIN_WINDOW_BYTES,
            in_flight: 0,
        }
    }
}

impl SftpTransferWindow {
    #[must_use]
    pub fn new(window_bytes: usize) -> Self {
        Self {
            max_in_flight: window_bytes.clamp(SFTP_MIN_WINDOW_BYTES, SFTP_MAX_WINDOW_BYTES),
            in_flight: 0,
        }
    }

    #[must_use]
    pub fn can_send(&self, chunk_len: usize) -> bool {
        self.in_flight.saturating_add(chunk_len) <= self.max_in_flight
    }

    pub fn record_sent(&mut self, chunk_len: usize) {
        self.in_flight = self.in_flight.saturating_add(chunk_len);
    }

    pub fn record_acked(&mut self, chunk_len: usize) {
        self.in_flight = self.in_flight.saturating_sub(chunk_len);
    }
}

/// Validate a drag-and-drop upload path using `symlink_metadata` (`lstat`) and canonical
/// resolution so crafted symlinks cannot trick `KoraShell` into uploading `/etc/shadow`
/// or `~/.ssh/id_ed25519`!
pub fn validate_safe_upload_path(path: &Path, allowed_root: Option<&Path>) -> Result<PathBuf> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("lstat failed for {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!(
            "refusing to upload symlink '{}' for security (resolve target explicitly)",
            path.display()
        );
    }
    if !meta.is_file() {
        bail!("upload target '{}' is not a regular file", path.display());
    }
    let canonical = std::fs::canonicalize(path)?;
    if let Some(root) = allowed_root {
        let canon_root = std::fs::canonicalize(root)?;
        if !canonical.starts_with(&canon_root) {
            bail!(
                "upload path '{}' escapes allowed root '{}'",
                canonical.display(),
                canon_root.display()
            );
        }
    }
    Ok(canonical)
}

/// Secure tmpfs Quick-Edit session for remote SFTP files (`0600`, shredded on drop).
pub struct QuickEditSession {
    local_path: PathBuf,
    remote_path: String,
    host: String,
}

impl QuickEditSession {
    /// Stage remote file bytes into `$XDG_RUNTIME_DIR/kora/edit/` with strict `0600` mode.
    pub fn create(
        edit_dir: &Path,
        host: impl Into<String>,
        remote_path: impl Into<String>,
        initial_bytes: &[u8],
    ) -> Result<Self> {
        std::fs::create_dir_all(edit_dir)?;
        let _ = std::fs::set_permissions(edit_dir, std::fs::Permissions::from_mode(0o700));
        let host = host.into();
        let remote_path = remote_path.into();
        let basename = Path::new(&remote_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("remote.txt")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            .collect::<String>();
        let local_path = edit_dir.join(format!("{}-{}-{}", std::process::id(), host, basename));
        std::fs::write(&local_path, initial_bytes)?;
        std::fs::set_permissions(&local_path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            local_path,
            remote_path,
            host,
        })
    }

    #[must_use]
    pub fn local_path(&self) -> &Path {
        &self.local_path
    }

    #[must_use]
    pub fn remote_path(&self) -> &str {
        &self.remote_path
    }

    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Read updated contents from the tmpfs edit file for atomic remote write-back.
    pub fn read_updated_bytes(&self) -> Result<Vec<u8>> {
        std::fs::read(&self.local_path)
            .with_context(|| format!("reading Quick-Edit file {}", self.local_path.display()))
    }

    /// Overwrite the tmpfs file with zeroes and unlink it immediately.
    pub fn shred_and_remove(&self) {
        if let Ok(meta) = std::fs::metadata(&self.local_path) {
            let len = (meta.len() as usize).min(16 * 1024 * 1024);
            let mut zeros = vec![0u8; len];
            let _ = std::fs::write(&self.local_path, &zeros);
            zeros.zeroize();
        }
        let _ = std::fs::remove_file(&self.local_path);
    }
}

impl Drop for QuickEditSession {
    fn drop(&mut self) {
        self.shred_and_remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_edit_stages_with_0600_and_shreds_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path_copy;
        {
            let sess = QuickEditSession::create(
                dir.path(),
                "prod-web",
                "/etc/nginx/nginx.conf",
                b"worker_processes auto;",
            )
            .unwrap();
            path_copy = sess.local_path().to_path_buf();
            let mode = std::fs::metadata(&path_copy).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            assert_eq!(sess.read_updated_bytes().unwrap(), b"worker_processes auto;");
        }
        assert!(!path_copy.exists());
    }

    #[test]
    fn symlink_upload_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&real, b"ok").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert!(validate_safe_upload_path(&real, Some(dir.path())).is_ok());
        assert!(validate_safe_upload_path(&link, Some(dir.path())).is_err());
    }
}
