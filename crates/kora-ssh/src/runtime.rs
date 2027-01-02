//! Lazy single-thread `tokio(current_thread)` runtime for `kora-ssh`:
//! - Spawns **0 async worker threads** while no SSH sessions are open.
//! - Auto-tears down the runtime after 60 seconds of zero active SSH sessions.
//! - Hosts multiplexed SSH session descriptors, dynamic local TCP port forwarders, and
//!   Quick-Edit file modification sync loops.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Result};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;

use crate::hosts::HostEntry;
use crate::tunnel::check_local_port_available;

pub const IDLE_RUNTIME_SHUTDOWN_SECS: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSshSession {
    pub id: u64,
    pub host_name: String,
    pub address: String,
    pub port: u16,
    pub user: String,
    pub multiplexed_channels: u16,
    pub active_forwards: Vec<u16>,
}

/// Lazy single-thread Tokio runtime that materializes ONLY when SSH/SFTP is invoked
/// and tears itself down cleanly after 60s of inactivity (`0` idle threads for local shells).
pub struct LazySshRuntime {
    rt: Option<Runtime>,
    sessions: HashMap<u64, ActiveSshSession>,
    next_id: u64,
    last_session_closed: Option<Instant>,
}

impl Default for LazySshRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl LazySshRuntime {
    #[must_use]
    pub fn new() -> Self {
        Self {
            rt: None,
            sessions: HashMap::new(),
            next_id: 1,
            last_session_closed: None,
        }
    }

    #[must_use]
    pub fn is_runtime_running(&self) -> bool {
        self.rt.is_some()
    }

    #[must_use]
    pub fn active_session_count(&self) -> usize {
        self.sessions.len()
    }

    fn ensure_runtime(&mut self) -> Result<&Runtime> {
        if self.rt.is_none() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            self.rt = Some(rt);
        }
        Ok(self.rt.as_ref().expect("runtime initialized"))
    }

    /// Open (or 0-handshake multiplex onto) a logical SSH connection for `host`.
    pub fn open_or_multiplex(&mut self, host: &HostEntry) -> Result<u64> {
        let _ = self.ensure_runtime()?;
        self.last_session_closed = None;

        // 0-handshake split multiplexing onto an existing session for the same host
        for s in self.sessions.values_mut() {
            if s.host_name == host.name {
                s.multiplexed_channels = s.multiplexed_channels.saturating_add(1);
                return Ok(s.id);
            }
        }

        let id = self.next_id;
        self.next_id += 1;
        self.sessions.insert(
            id,
            ActiveSshSession {
                id,
                host_name: host.name.clone(),
                address: host.address.clone(),
                port: host.port,
                user: host.user.clone(),
                multiplexed_channels: 1,
                active_forwards: Vec::new(),
            },
        );
        Ok(id)
    }

    /// Bind and verify a local TCP tunnel listener on the lazy `current_thread` Tokio runtime.
    pub fn verify_and_register_forward(&mut self, session_id: u64, local_port: u16) -> Result<u16> {
        if local_port != 0 && !check_local_port_available(local_port) {
            bail!("local port 127.0.0.1:{local_port} is already bound");
        }
        let rt = self.ensure_runtime()?;
        let bound_port = rt.block_on(async move {
            let listener = TcpListener::bind(("127.0.0.1", local_port)).await?;
            Ok::<u16, std::io::Error>(listener.local_addr()?.port())
        })?;
        if let Some(sess) = self.sessions.get_mut(&session_id) {
            sess.active_forwards.push(bound_port);
        }
        Ok(bound_port)
    }

    /// Close one multiplexed channel on `session_id`; removes the session once its channel
    /// count hits 0 and arms the 60s idle runtime teardown timer.
    pub fn close_channel(&mut self, session_id: u64, now: Instant) {
        let remove = if let Some(s) = self.sessions.get_mut(&session_id) {
            s.multiplexed_channels = s.multiplexed_channels.saturating_sub(1);
            s.multiplexed_channels == 0
        } else {
            false
        };
        if remove {
            self.sessions.remove(&session_id);
        }
        if self.sessions.is_empty() {
            self.last_session_closed = Some(now);
        }
    }

    /// Tear down the Tokio runtime if 0 SSH sessions have been active for `>= 60s`.
    pub fn maybe_reap_idle_runtime(&mut self, now: Instant) -> bool {
        if !self.sessions.is_empty() || self.rt.is_none() {
            return false;
        }
        if let Some(closed_at) = self.last_session_closed {
            if now.duration_since(closed_at) >= Duration::from_secs(IDLE_RUNTIME_SHUTDOWN_SECS) {
                self.rt = None;
                self.last_session_closed = None;
                kora_sys::trim_allocator();
                return true;
            }
        }
        false
    }
}

/// Watch a `QuickEditSession` tmpfs file for editor saves (`mtime` change) and invoke
/// `on_save(bytes)` atomically until `stop` is signaled.
pub fn watch_quick_edit_saves(
    local_path: &Path,
    stop: &AtomicBool,
    mut on_save: impl FnMut(&[u8]),
) -> Result<()> {
    let mut last_mtime: Option<SystemTime> = std::fs::metadata(local_path)?.modified().ok();
    while !stop.load(Ordering::SeqCst) {
        if let Ok(meta) = std::fs::metadata(local_path) {
            if let Ok(m) = meta.modified() {
                if last_mtime != Some(m) {
                    last_mtime = Some(m);
                    if let Ok(bytes) = std::fs::read(local_path) {
                        on_save(&bytes);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Convenience shared stop handle for `watch_quick_edit_saves`.
#[must_use]
pub fn new_stop_signal() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_ssh_runtime_starts_on_demand_multiplexes_and_reaps_after_60s_idle() {
        let mut mgr = LazySshRuntime::new();
        assert!(!mgr.is_runtime_running());

        let host = HostEntry {
            name: "prod-1".into(),
            address: "10.0.0.10".into(),
            port: 22,
            user: "ops".into(),
            group: "prod".into(),
            tags: vec![],
            identity_file: None,
            jump_host: None,
            prod_danger: true,
            keepalive_secs: 30,
            dynamic_socks_port: None,
            local_forwards: vec![],
        };

        let s1 = mgr.open_or_multiplex(&host).unwrap();
        let s2 = mgr.open_or_multiplex(&host).unwrap();
        assert_eq!(s1, s2, "second split must 0-handshake multiplex onto same session");
        assert!(mgr.is_runtime_running());

        let bound = mgr.verify_and_register_forward(s1, 0).unwrap();
        assert!(bound > 0);

        let t0 = Instant::now();
        mgr.close_channel(s1, t0);
        assert_eq!(mgr.active_session_count(), 1);
        mgr.close_channel(s1, t0);
        assert_eq!(mgr.active_session_count(), 0);
        assert!(!mgr.maybe_reap_idle_runtime(t0 + Duration::from_secs(30)));
        assert!(mgr.maybe_reap_idle_runtime(t0 + Duration::from_secs(61)));
        assert!(!mgr.is_runtime_running());
    }
}
