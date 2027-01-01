//! Local Unix domain socket IPC protocol between `sp` CLI, supervisor, and `sp-panel`.
//!
//! Each message is a single JSON line (`\n`-delimited). Simple, debuggable,
//! zero external server dependencies, and strictly local to the current user.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Snapshot of a managed X11 top-level window returned over IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSummary {
    pub id: u32,
    pub title: String,
    pub app_class: String,
    pub desktop: i32,
    pub active: bool,
    pub minimized: bool,
    pub urgent: bool,
}

/// Snapshot of a virtual desktop / workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSummary {
    pub index: u32,
    pub name: String,
    pub active: bool,
    pub window_count: usize,
}

/// Detailed live status returned by `IpcRequest::Status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PanelStatus {
    pub version: String,
    pub pid: u32,
    pub uptime_secs: u64,
    pub display: String,
    pub monitor: String,
    pub geometry: String,
    pub position: String,
    pub theme: String,
    pub window_count: usize,
    pub workspace_count: usize,
    pub active_workspace: u32,
    pub tray_icon_count: usize,
    pub cpu_percent: f32,
    pub mem_percent: f32,
}

/// Commands sent from CLI / supervisor to the running panel over Unix socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    Status,
    Reload,
    ToggleLauncher,
    ListWindows,
    ListWorkspaces,
    FocusWindow { id: u32 },
    MinimizeWindow { id: u32 },
    CloseWindow { id: u32 },
    SwitchWorkspace { index: u32 },
    Shutdown,
}

/// Responses returned by the running panel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcResponse {
    Pong {
        version: String,
        pid: u32,
        uptime_secs: u64,
    },
    Status(PanelStatus),
    Ok {
        message: String,
    },
    Windows {
        windows: Vec<WindowSummary>,
    },
    Workspaces {
        workspaces: Vec<WorkspaceSummary>,
    },
    Error {
        message: String,
    },
}

/// Send one request over the panel's Unix domain socket and read one JSON-line reply.
#[cfg(unix)]
pub fn send_request(
    socket_path: &Path,
    request: &IpcRequest,
    timeout: Duration,
) -> std::io::Result<IpcResponse> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let mut payload = serde_json::to_string(request)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    payload.push('\n');
    stream.write_all(payload.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "panel closed IPC connection without replying",
        ));
    }
    serde_json::from_str::<IpcResponse>(line.trim())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[cfg(not(unix))]
pub fn send_request(
    _socket_path: &Path,
    _request: &IpcRequest,
    _timeout: Duration,
) -> std::io::Result<IpcResponse> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Unix socket IPC is only supported on Linux/Unix",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_and_response_roundtrip() {
        let req = IpcRequest::FocusWindow { id: 0x0040_0001 };
        let json = serde_json::to_string(&req).unwrap();
        let back: IpcRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, req);

        let resp = IpcResponse::Pong {
            version: "0.1.0".into(),
            pid: 1234,
            uptime_secs: 42,
        };
        let json = serde_json::to_string(&resp).unwrap();
        let back: IpcResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back, resp);
    }
}
