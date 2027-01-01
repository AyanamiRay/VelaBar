//! Unified panel health probe — one implementation, every caller.
//!
//! Directly modeled on `SmooAI/smooth`'s `daemon_health.rs`:
//! - Never errors on a down panel: an unreachable panel is a structured `Health` result.
//! - Distinguishes `Up`, `Down`, and `Foreign` (stale/incompatible endpoint).
//! - Produces consistent two-line actionable failure diagnostics ("what's wrong" + "what to run").

use std::path::Path;
use std::time::Duration;

use crate::ipc::{self, IpcRequest, IpcResponse, PanelStatus};

/// Default timeout for interactive CLI health checks.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// What a probe found.
#[derive(Debug, Clone, PartialEq)]
pub enum Health {
    Up { status: PanelStatus },
    Foreign { detail: String },
    Down { reason: String },
}

impl Health {
    #[must_use]
    pub fn is_up(&self) -> bool {
        matches!(self, Self::Up { .. })
    }

    /// Two lines for an unusable panel: what is wrong, then what to do about it.
    /// Returns `None` when the panel is healthy.
    #[must_use]
    pub fn failure_lines(&self, socket_path: &Path) -> Option<[String; 2]> {
        match self {
            Self::Up { .. } => None,
            Self::Down { reason } => Some([
                format!(
                    "not running \u{2014} nothing answering at {} ({reason})",
                    socket_path.display()
                ),
                "Start it with: sp up".to_string(),
            ]),
            Self::Foreign { detail } => Some([
                format!(
                    "unreachable \u{2014} {} returned unexpected response ({detail})",
                    socket_path.display()
                ),
                "Run `sp doctor --fix` to inspect or clean stale runtime files".to_string(),
            ]),
        }
    }
}

/// Probe the running panel via its Unix domain socket.
#[must_use]
pub fn probe(socket_path: &Path) -> Health {
    probe_with_timeout(socket_path, PROBE_TIMEOUT)
}

/// Probe with a custom timeout.
#[must_use]
pub fn probe_with_timeout(socket_path: &Path, timeout: Duration) -> Health {
    if !socket_path.exists() {
        return Health::Down {
            reason: "socket not present".to_string(),
        };
    }
    match ipc::send_request(socket_path, &IpcRequest::Status, timeout) {
        Ok(IpcResponse::Status(status)) => Health::Up { status },
        Ok(IpcResponse::Error { message }) => Health::Foreign { detail: message },
        Ok(other) => Health::Foreign {
            detail: format!("unexpected reply: {other:?}"),
        },
        Err(e) => Health::Down {
            reason: humanize_io_error(&e),
        },
    }
}

/// Fast ping probe used by the supervisor heartbeat loop.
#[must_use]
pub fn ping(socket_path: &Path, timeout: Duration) -> bool {
    matches!(
        ipc::send_request(socket_path, &IpcRequest::Ping, timeout),
        Ok(IpcResponse::Pong { .. })
    )
}

fn humanize_io_error(e: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::ConnectionRefused => "connection refused (stale socket)".to_string(),
        ErrorKind::NotFound => "socket not present".to_string(),
        ErrorKind::TimedOut | ErrorKind::WouldBlock => "timed out waiting for reply".to_string(),
        ErrorKind::PermissionDenied => "permission denied".to_string(),
        _ => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_socket_classifies_as_down_with_actionable_hint() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("missing.sock");
        let h = probe(&sock);
        assert!(!h.is_up());
        let [what, fix] = h.failure_lines(&sock).unwrap();
        assert!(what.contains("not running"), "{what}");
        assert!(fix.contains("sp up"), "{fix}");
    }
}
