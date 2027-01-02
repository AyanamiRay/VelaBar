//! Local TCP port conflict precheck & Auto Port-Forward Hint detector for remote dev servers.

use std::net::TcpListener;
use std::sync::OnceLock;

use regex_lite::Regex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortHint {
    pub bind_addr: String,
    pub port: u16,
}

/// Check whether `127.0.0.1:<port>` is free locally before opening an SSH local/dynamic tunnel.
#[must_use]
pub fn check_local_port_available(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Scan remote terminal output lines for listening web/dev ports (e.g. `http://localhost:5173`,
/// `Listening on 0.0.0.0:8080`, `127.0.0.1:3000`) to offer 1-click Auto Port-Forwarding!
#[must_use]
pub fn detect_listening_port_hint(line: &str) -> Option<PortHint> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)(?:localhost|127\.0\.0\.1|0\.0\.0\.0|\[::\]):(\d{2,5})")
            .expect("valid port regex")
    });
    let caps = re.captures(line)?;
    let port: u16 = caps.get(1)?.as_str().parse().ok()?;
    if port < 80 {
        return None;
    }
    let full = caps.get(0)?.as_str();
    let bind_addr = full.rsplit_once(':').map(|(h, _)| h).unwrap_or("127.0.0.1");
    Some(PortHint {
        bind_addr: bind_addr.to_string(),
        port,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_dev_server_listening_ports() {
        let h = detect_listening_port_hint("  ➜  Local:   http://localhost:5173/").unwrap();
        assert_eq!(h.port, 5173);
        let h2 = detect_listening_port_hint("Server listening on 0.0.0.0:8080").unwrap();
        assert_eq!(h2.port, 8080);
    }
}
