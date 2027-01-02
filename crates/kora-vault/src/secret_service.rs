//! Optional Freedesktop Secret Service (`org.freedesktop.secrets`) probe & priority backend
//! (KWallet 6 / GNOME Keyring / KeePassXC) complementing the encrypted local `vault.enc`.

use zbus::blocking::{Connection, Proxy};

/// Probe whether a Freedesktop Secret Service daemon (`org.freedesktop.secrets`) is
/// currently active on the user's D-Bus session bus.
#[must_use]
pub fn is_secret_service_available() -> bool {
    let Ok(conn) = Connection::session() else {
        return false;
    };
    Proxy::new(
        &conn,
        "org.freedesktop.secrets",
        "/org/freedesktop/secrets",
        "org.freedesktop.Secret.Service",
    )
    .and_then(|p| p.get_property::<Vec<zbus::zvariant::OwnedObjectPath>>("Collections"))
    .is_ok()
}

/// Active credential storage strategy chosen at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultBackendKind {
    FreedesktopSecretService,
    LocalEncryptedVault,
}

/// Select the preferred credential backend (`org.freedesktop.secrets` first, falling back
/// transparently to local Argon2id + XChaCha20-Poly1305 `vault.enc`).
#[must_use]
pub fn detect_preferred_backend() -> VaultBackendKind {
    if is_secret_service_available() {
        VaultBackendKind::FreedesktopSecretService
    } else {
        VaultBackendKind::LocalEncryptedVault
    }
}
