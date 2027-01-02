//! Unified Argon2id + XChaCha20-Poly1305 encrypted credential vault (`~/.local/share/kora/vault.enc`).
//!
//! Security Guarantees:
//! - File permissions strictly enforced `0600` on Unix.
//! - Master key (`32 B`) is locked in RAM via `kora_sys::lock_secret_memory` (`mlock` + `MADV_DONTDUMP`)
//!   and scrubbed via `zeroize` immediately on lock, idle timeout, `KoraLock` broadcast, or drop.
//! - Shared across `KoraShell` (SSH passwords) and `KoraAI` (provider API keys) with zero plaintext
//!   secrets ever written to `hosts.toml` or `ai.toml`.

#![forbid(unsafe_code)]

pub mod secret_service;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

const VAULT_MAGIC: &[u8; 4] = b"KVLT";
const VAULT_VERSION: u8 = 1;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
const HEADER_LEN: usize = 4 + 1 + SALT_LEN + NONCE_LEN;

#[derive(Debug, Default, Serialize, Deserialize)]
struct VaultPayload {
    secrets: BTreeMap<String, String>,
}

/// Live in-memory encrypted vault handle supporting instant lock & zeroize scrubbing.
pub struct KoraVault {
    path: PathBuf,
    salt: [u8; SALT_LEN],
    master_key: Option<Zeroizing<[u8; 32]>>,
    secrets: BTreeMap<String, Zeroizing<String>>,
    last_access: Instant,
    lock_timeout: Duration,
}

impl KoraVault {
    #[must_use]
    pub fn open_locked(path: PathBuf, lock_timeout_mins: u64) -> Self {
        Self {
            path,
            salt: [0u8; SALT_LEN],
            master_key: None,
            secrets: BTreeMap::new(),
            last_access: Instant::now(),
            lock_timeout: Duration::from_secs(lock_timeout_mins.clamp(1, 240) * 60),
        }
    }

    #[must_use]
    pub fn is_unlocked(&self) -> bool {
        self.master_key.is_some()
    }

    /// Initialize a brand-new vault with `master_password` (scrubs `master_password` in place).
    pub fn create_and_unlock(&mut self, master_password: &mut String) -> Result<()> {
        let mut salt = [0u8; SALT_LEN];
        getrandom::getrandom(&mut salt).map_err(|e| anyhow::anyhow!("CSPRNG failed: {e}"))?;
        let key = derive_key(master_password.as_bytes(), &salt)?;
        master_password.zeroize();

        self.lock_now();
        let _ = kora_sys::lock_secret_memory(key.as_slice());
        self.salt = salt;
        self.master_key = Some(key);
        self.last_access = Instant::now();
        self.persist()
    }

    /// Unlock an existing `vault.enc` file with `master_password` (scrubs `master_password` in place).
    pub fn unlock(&mut self, master_password: &mut String) -> Result<()> {
        if !self.path.is_file() {
            return self.create_and_unlock(master_password);
        }
        let raw = std::fs::read(&self.path)
            .with_context(|| format!("reading {}", self.path.display()))?;
        if raw.len() <= HEADER_LEN || &raw[0..4] != VAULT_MAGIC || raw[4] != VAULT_VERSION {
            master_password.zeroize();
            bail!("invalid or unsupported vault.enc header");
        }
        let mut salt = [0u8; SALT_LEN];
        salt.copy_from_slice(&raw[5..5 + SALT_LEN]);
        let mut nonce_bytes = [0u8; NONCE_LEN];
        nonce_bytes.copy_from_slice(&raw[5 + SALT_LEN..HEADER_LEN]);
        let ciphertext = &raw[HEADER_LEN..];

        let key = derive_key(master_password.as_bytes(), &salt)?;
        master_password.zeroize();

        let cipher = XChaCha20Poly1305::new(key.as_slice().into());
        let mut plaintext = cipher
            .decrypt(XNonce::from_slice(&nonce_bytes), ciphertext)
            .map_err(|_| anyhow::anyhow!("vault unlock failed: wrong master password or corrupted file"))?;

        let payload: VaultPayload = serde_json::from_slice(&plaintext)
            .context("parsing decrypted vault payload")?;
        plaintext.zeroize();

        self.lock_now();
        let _ = kora_sys::lock_secret_memory(key.as_slice());
        self.salt = salt;
        self.master_key = Some(key);
        for (k, v) in payload.secrets {
            self.secrets.insert(k, Zeroizing::new(v));
        }
        self.last_access = Instant::now();
        Ok(())
    }

    /// Retrieve a secret by namespaced key (e.g. `ssh:prod-web-01` or `ai:deepseek`), returning
    /// a `Zeroizing<String>` that automatically wipes itself on drop.
    pub fn get(&mut self, key: &str) -> Result<Option<Zeroizing<String>>> {
        self.check_timeout();
        if !self.is_unlocked() {
            bail!("vault is locked");
        }
        self.last_access = Instant::now();
        Ok(self.secrets.get(key).cloned())
    }

    /// Store or overwrite a secret and atomically re-encrypt `vault.enc` with a fresh XNonce.
    pub fn set(&mut self, key: impl Into<String>, value: String) -> Result<()> {
        self.check_timeout();
        if !self.is_unlocked() {
            bail!("vault is locked");
        }
        self.secrets.insert(key.into(), Zeroizing::new(value));
        self.last_access = Instant::now();
        self.persist()
    }

    /// Remove a secret and persist.
    pub fn remove(&mut self, key: &str) -> Result<bool> {
        self.check_timeout();
        if !self.is_unlocked() {
            bail!("vault is locked");
        }
        let existed = self.secrets.remove(key).is_some();
        self.last_access = Instant::now();
        if existed {
            self.persist()?;
        }
        Ok(existed)
    }

    /// Immediately zeroize all decrypted secrets and the `mlock`ed master key (called on screen lock!).
    pub fn lock_now(&mut self) {
        self.secrets.clear();
        if let Some(key) = self.master_key.take() {
            kora_sys::unlock_secret_memory(key.as_slice());
            drop(key);
        }
    }

    /// Enforce idle auto-lock timeout (`vault.lock_timeout_mins`).
    pub fn check_timeout(&mut self) {
        if self.is_unlocked() && self.last_access.elapsed() >= self.lock_timeout {
            self.lock_now();
        }
    }

    fn persist(&self) -> Result<()> {
        let Some(key) = &self.master_key else {
            bail!("cannot persist locked vault");
        };
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }

        let plain_map: BTreeMap<String, String> = self
            .secrets
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().to_string()))
            .collect();
        let mut plain_bytes = serde_json::to_vec(&VaultPayload { secrets: plain_map })?;

        let mut nonce = [0u8; NONCE_LEN];
        getrandom::getrandom(&mut nonce).map_err(|e| anyhow::anyhow!("CSPRNG failed: {e}"))?;
        let cipher = XChaCha20Poly1305::new(key.as_slice().into());
        let ciphertext = cipher
            .encrypt(XNonce::from_slice(&nonce), plain_bytes.as_slice())
            .map_err(|_| anyhow::anyhow!("vault encryption failed"))?;
        plain_bytes.zeroize();

        let mut out = Vec::with_capacity(HEADER_LEN + ciphertext.len());
        out.extend_from_slice(VAULT_MAGIC);
        out.push(VAULT_VERSION);
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ciphertext);

        let tmp = self.path.with_extension("enc.tmp");
        std::fs::write(&tmp, &out)?;
        enforce_mode_0600(&tmp)?;
        std::fs::rename(&tmp, &self.path)?;
        enforce_mode_0600(&self.path)?;
        Ok(())
    }
}

impl Drop for KoraVault {
    fn drop(&mut self) {
        self.lock_now();
    }
}

fn derive_key(password: &[u8], salt: &[u8; SALT_LEN]) -> Result<Zeroizing<[u8; 32]>> {
    // Argon2id (t=2, m=19 MiB, p=1) — OWASP-compliant interactive strength, fast unlock (~80ms)
    let params = Params::new(19 * 1024, 2, 1, Some(32))
        .map_err(|e| anyhow::anyhow!("argon2 params: {e}"))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon
        .hash_password_into(password, salt, key.as_mut())
        .map_err(|e| anyhow::anyhow!("argon2 derive: {e}"))?;
    Ok(key)
}

fn enforce_mode_0600(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_encrypts_unlocks_rejects_wrong_password_and_zeroizes_on_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.enc");

        let mut v = KoraVault::open_locked(path.clone(), 15);
        let mut pw = String::from("CorrectHorseBatteryStaple!");
        v.create_and_unlock(&mut pw).unwrap();
        assert!(pw.is_empty());
        v.set("ai:deepseek", "sk-live-secret-999".into()).unwrap();
        v.lock_now();
        assert!(!v.is_unlocked());
        assert!(v.get("ai:deepseek").is_err());

        // Wrong password must fail
        let mut bad = String::from("wrong-pass");
        assert!(v.unlock(&mut bad).is_err());

        // Correct password decrypts cleanly
        let mut ok = String::from("CorrectHorseBatteryStaple!");
        v.unlock(&mut ok).unwrap();
        let sec = v.get("ai:deepseek").unwrap().unwrap();
        assert_eq!(sec.as_str(), "sk-live-secret-999");
    }
}
