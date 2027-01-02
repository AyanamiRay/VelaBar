//! KoraClip (`kora-clip` / `kclip`) — RAM-only Wayland clipboard history & `KoraShot`
//! persistence host (embeddable inside 3-in-1 `kora-daemon`).
//!
//! Security & Memory invariants:
//! - Strictly RAM-only (NEVER writes clipboard history to disk!).
//! - Hard caps: `<= 50` text items, `<= 10` PNG images, total payload `<= 8 MiB`.
//! - Automatically ignores entries tagged with `x-kde-passwordManagerHint=secret` OR
//!   containing secrets detected by `kora-redact`.

#![forbid(unsafe_code)]

pub mod cli;
use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

pub const MAX_TEXT_ITEMS: usize = 50;
pub const MAX_IMAGE_ITEMS: usize = 10;
pub const MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipPayload {
    Text(String),
    PngImage { label: String, bytes: Vec<u8> },
}

impl ClipPayload {
    #[must_use]
    pub fn byte_len(&self) -> usize {
        match self {
            Self::Text(s) => s.len(),
            Self::PngImage { label, bytes } => label.len() + bytes.len(),
        }
    }

    pub fn zeroize_bytes(&mut self) {
        match self {
            Self::Text(s) => s.zeroize(),
            Self::PngImage { label, bytes } => {
                label.zeroize();
                bytes.zeroize();
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipEntry {
    pub id: u64,
    pub mime: String,
    pub payload: ClipPayload,
}

/// Bounded RAM-only clipboard store with password-manager & secret filtering.
#[derive(Debug, Default)]
pub struct ClipboardStore {
    next_id: u64,
    entries: VecDeque<ClipEntry>,
    total_bytes: usize,
}

impl ClipboardStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Push text into clipboard history. Returns `None` if skipped as secret/password-manager data.
    pub fn push_text(
        &mut self,
        text: &str,
        offered_mimes: &[&str],
        password_manager_secret: bool,
    ) -> Option<u64> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        if password_manager_secret
            || offered_mimes
                .iter()
                .any(|m| m.eq_ignore_ascii_case("x-kde-passwordManagerHint"))
        {
            return None;
        }
        if kora_redact::contains_secret(trimmed) {
            return None;
        }
        if trimmed.len() > MAX_TOTAL_BYTES / 2 {
            return None;
        }

        // Deduplicate identical top entry
        if let Some(front) = self.entries.front() {
            if matches!(&front.payload, ClipPayload::Text(s) if s == text) {
                return Some(front.id);
            }
        }

        self.next_id += 1;
        let id = self.next_id;
        let entry = ClipEntry {
            id,
            mime: "text/plain;charset=utf-8".into(),
            payload: ClipPayload::Text(text.to_string()),
        };
        self.total_bytes += entry.payload.byte_len();
        self.entries.push_front(entry);
        self.enforce_caps();
        Some(id)
    }

    /// Host a PNG-compressed image (e.g. from `KoraShot`) strictly within the 8 MiB RAM budget.
    pub fn push_png(&mut self, label: impl Into<String>, png_bytes: Vec<u8>) -> Option<u64> {
        if png_bytes.is_empty() || png_bytes.len() > MAX_TOTAL_BYTES / 2 {
            return None;
        }
        self.next_id += 1;
        let id = self.next_id;
        let entry = ClipEntry {
            id,
            mime: "image/png".into(),
            payload: ClipPayload::PngImage {
                label: label.into(),
                bytes: png_bytes,
            },
        };
        self.total_bytes += entry.payload.byte_len();
        self.entries.push_front(entry);
        self.enforce_caps();
        Some(id)
    }

    pub fn clear_and_zeroize(&mut self) {
        for entry in &mut self.entries {
            entry.payload.zeroize_bytes();
        }
        self.entries.clear();
        self.total_bytes = 0;
        kora_sys::trim_allocator();
    }

    #[must_use]
    pub fn entries(&self) -> &VecDeque<ClipEntry> {
        &self.entries
    }

    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    fn enforce_caps(&mut self) {
        let mut text_count = 0usize;
        let mut img_count = 0usize;
        let mut kept = VecDeque::with_capacity(self.entries.len());
        let mut bytes = 0usize;

        while let Some(mut item) = self.entries.pop_front() {
            let sz = item.payload.byte_len();
            let ok = match &item.payload {
                ClipPayload::Text(_) => {
                    text_count += 1;
                    text_count <= MAX_TEXT_ITEMS
                }
                ClipPayload::PngImage { .. } => {
                    img_count += 1;
                    img_count <= MAX_IMAGE_ITEMS
                }
            };
            if ok && bytes + sz <= MAX_TOTAL_BYTES {
                bytes += sz;
                kept.push_back(item);
            } else {
                item.payload.zeroize_bytes();
            }
        }
        self.entries = kept;
        self.total_bytes = bytes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_password_manager_and_secrets_and_enforces_8mb_cap() {
        let mut store = ClipboardStore::new();
        assert!(store
            .push_text("secret", &["x-kde-passwordManagerHint"], false)
            .is_none());
        assert!(store
            .push_text("ghp_1234567890abcdef1234567890abcdef1234", &["text/plain"], false)
            .is_none());
        assert!(store.push_text("hello kora", &["text/plain"], false).is_some());
        assert_eq!(store.entries().len(), 1);

        // Push 12 PNGs -> capped at MAX_IMAGE_ITEMS (10)
        for i in 0..12 {
            store.push_png(format!("shot-{i}"), vec![0x89, b'P', b'N', b'G', i as u8]);
        }
        let imgs = store
            .entries()
            .iter()
            .filter(|e| matches!(e.payload, ClipPayload::PngImage { .. }))
            .count();
        assert_eq!(imgs, MAX_IMAGE_ITEMS);
        assert!(store.total_bytes() <= MAX_TOTAL_BYTES);
    }
}
