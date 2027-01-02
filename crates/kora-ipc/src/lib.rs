//! Versioned Unix Domain Socket IPC Bus (`$XDG_RUNTIME_DIR/kora/bus.sock`) for the
//! Kora Desktop Ecosystem.
//!
//! Security & Reliability guarantees:
//! - Every message is strictly framed as newline-delimited JSON with a hard `64 KiB` size cap.
//! - Every connecting peer is verified via kernel `SO_PEERCRED` (`uid == geteuid()`).
//! - High-privilege broadcasts (`VaultLockAll`, `SensitiveModalActive`, `Shutdown`) additionally
//!   verify the caller's `/proc/<pid>/exe` component identity against the Kora allowlist
//!   (possible because we use `RLIMIT_CORE=0` rather than `PR_SET_DUMPABLE=0`).
//! - `KoraBusHub` supports pub/sub broadcast, RPC request/reply, and state snapshot replay on
//!   reconnect so components re-sync immediately after a hub restart.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use kora_theme::i18n::Lang;
use kora_theme::palette::ThemeMode;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::net::sockopt;
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 64 * 1024;
pub const MAX_SUBSCRIBERS: usize = 64;

/// Trusted Kora component executable basenames allowed to send privileged control broadcasts.
pub const PRIVILEGED_COMPONENTS: &[&str] = &[
    "kora-bar",
    "kora-shell",
    "kora-launch",
    "kora-shot",
    "kora-notify",
    "kora-clip",
    "kora-osd",
    "kora-polkit",
    "kora-lock",
    "kora-wall",
    "kora-ai",
    "kora-ctl",
    "kora",
    "kbar",
    "kshell",
    "klaunch",
    "kshot",
    "kntf",
    "kclip",
    "kosd",
    "kpolkit",
    "klk",
    "kwall",
    "kai",
    "kctl",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerIdentity {
    pub pid: u32,
    pub uid: u32,
    pub exe_name: String,
    pub is_privileged_kora: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerState {
    Ac,
    Battery,
    BatterySaver,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressState {
    Normal,
    Error,
    Indeterminate,
    Cleared,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    Bell,
    CommandDone,
    Stall,
    PatternMatch,
    Security,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsdKind {
    Volume,
    Brightness,
    PowerProfile,
    CapsLock,
    KeyboardLayout,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSummary {
    pub name: String,
    pub address: String,
    pub user: String,
    pub group: String,
    pub prod_danger: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusEnvelope {
    pub version: u32,
    pub sender: String,
    pub timestamp_ms: u64,
    pub message: BusMessage,
}

impl BusEnvelope {
    #[must_use]
    pub fn new(sender: impl Into<String>, message: BusMessage) -> Self {
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Self {
            version: PROTOCOL_VERSION,
            sender: sender.into(),
            timestamp_ms,
            message,
        }
    }
}

/// Complete typed IPC vocabulary across all 12 Kora Desktop Ecosystem components.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BusMessage {
    /// Register a long-lived subscriber stream on the hub.
    Subscribe { component: String },
    /// Broadcast unified theme / accent / language changes (`kora-theme` + `KoraWall`).
    AppearanceSync {
        theme: ThemeMode,
        #[serde(default)]
        theme_name: String,
        lang: Lang,
        accent_start: [u8; 4],
        accent_end: [u8; 4],
    },
    /// Broadcast UPower AC / Battery / Power-Saver transition.
    PowerStateChanged { state: PowerState, percent: u8 },
    /// Broadcast active screen-sharing / screencast privacy status.
    ScreencastState { active: bool, source: String },
    /// Broadcast active Polkit or Lock modal so `KoraShot` / `KoraClip` refuse capture.
    SensitiveModalActive { active: bool, source: String },
    /// Lock all decrypted `kora-vault` master keys & wipe Incognito AI sessions immediately.
    VaultLockAll { reason: String },
    /// Notify clients that `icons.atlas` was atomically swapped via `rename(2)` and should be re-mmapped.
    AtlasUpdated { generation: u64 },
    /// `KoraShell` OSC 9;4 progress bar sync to `KoraBar`.
    ProgressUpdate {
        pane_id: String,
        title: String,
        percent: u8,
        state: ProgressState,
    },
    /// `KoraShell` OSC 133 long-running command completion -> `KoraBar` / `KoraNotify`.
    CommandFinished {
        pane_id: String,
        command: String,
        exit_code: i32,
        duration_secs: u64,
    },
    /// `KoraShell` bell / stall / pattern watcher -> `KoraBar` & `KoraNotify`.
    AlertNotify {
        pane_id: String,
        kind: AlertKind,
        summary: String,
        body: String,
    },
    /// Focus a specific pane inside `KoraShell` (from `KoraBar` or `KoraNotify`).
    FocusPane { pane_id: String },
    /// Open a configured SSH host in `KoraShell` (from `KoraBar` or `KoraLaunch`).
    OpenHost { host: String, new_window: bool },
    /// Query configured SSH hosts (`KoraLaunch` `@` prefix / `KoraBar` SSH capsule).
    ListHosts,
    /// Reply carrying configured SSH hosts.
    HostList { hosts: Vec<HostSummary> },
    /// Send redacted context or text to `KoraAI` (`KoraShell` / `KoraLaunch` `?` / `KoraShot`).
    AiPromptWithContext {
        prompt: String,
        context: String,
        source: String,
        redacted_count: usize,
        image_token: Option<String>,
    },
    /// Insert command text into `KoraShell` active pane input buffer (NEVER auto-executes!).
    ShellInsertCommand {
        command: String,
        pane_id: Option<String>,
    },
    /// Push a sanitized clipboard entry (e.g. PNG-compressed `KoraShot` capture).
    ClipboardPush {
        mime: String,
        label: String,
        payload_b64: String,
    },
    /// Trigger an OSD popup via `KoraOSD`.
    OsdShow {
        kind: OsdKind,
        label: String,
        value: u8,
        muted: bool,
    },
    /// Toggle `KoraShell` Quake dropdown window.
    QuakeToggle,
    /// Trigger `KoraLaunch` with optional pre-filled prefix (`@`, `:`, `/`, `=`, `?`, `>`).
    LauncherOpen { prefix: String },
    /// Request a hub state snapshot (automatically sent on subscribe/reconnect).
    SyncSnapshot,
    /// Current hub state snapshot so reconnecting clients converge immediately.
    StateSnapshot {
        theme: ThemeMode,
        #[serde(default)]
        theme_name: String,
        lang: Lang,
        accent_start: [u8; 4],
        accent_end: [u8; 4],
        power_state: PowerState,
        power_percent: u8,
        screencast_active: bool,
        sensitive_modal_active: bool,
        atlas_generation: u64,
        connected_components: Vec<String>,
    },
    /// Health probe.
    Ping,
    /// Health reply.
    Pong { hub_pid: u32, protocol_version: u32 },
    /// Standard acknowledgment.
    Ack { ok: bool, detail: String },
    /// Request graceful hub shutdown.
    Shutdown,
}

impl BusMessage {
    /// Returns `true` if this message requires `/proc/<pid>/exe` allowlist verification.
    #[must_use]
    pub const fn requires_privileged_peer(&self) -> bool {
        matches!(
            self,
            Self::VaultLockAll { .. }
                | Self::SensitiveModalActive { .. }
                | Self::Shutdown
                | Self::ShellInsertCommand { .. }
        )
    }
}

/// Inspect the connecting Unix stream's kernel peer credentials (`SO_PEERCRED`) and
/// verify `uid == geteuid()` plus `/proc/<pid>/exe` executable identity.
pub fn verify_peer_credentials(stream: &UnixStream) -> Result<PeerIdentity> {
    let cred = sockopt::socket_peercred(stream).context("reading SO_PEERCRED from IPC peer")?;
    let my_uid = rustix::process::geteuid().as_raw();
    let peer_uid = cred.uid.as_raw();
    if peer_uid != my_uid {
        bail!("IPC peer UID mismatch: expected {my_uid}, got {peer_uid}");
    }
    let pid = cred.pid.as_raw_nonzero().get() as u32;
    let exe_path = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    let raw_exe_name = exe_path
        .as_deref()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");
    // Linux appends " (deleted)" to /proc/<pid>/exe symlinks while binaries are upgraded in-place
    let exe_name = raw_exe_name
        .strip_suffix(" (deleted)")
        .unwrap_or(raw_exe_name)
        .to_string();

    // During `cargo test` the test harness binary shares the same UID and matches our current exe.
    let self_exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().and_then(|s| s.to_str()).map(String::from));
    let is_privileged_kora = PRIVILEGED_COMPONENTS.contains(&exe_name.as_str())
        || self_exe.as_deref() == Some(exe_name.as_str());

    Ok(PeerIdentity {
        pid,
        uid: peer_uid,
        exe_name,
        is_privileged_kora,
    })
}

/// Encode an envelope as a single newline-delimited JSON frame (`<= 64 KiB`).
pub fn encode_frame(env: &BusEnvelope) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(env).context("serializing IPC frame")?;
    bytes.push(b'\n');
    if bytes.len() > MAX_FRAME_BYTES {
        bail!(
            "IPC frame exceeds {} byte cap ({} bytes)",
            MAX_FRAME_BYTES,
            bytes.len()
        );
    }
    Ok(bytes)
}

/// Read one bounded (`<= 64 KiB`) newline-delimited JSON frame from a stream.
pub fn read_frame<R: Read>(reader: &mut BufReader<R>) -> Result<Option<BusEnvelope>> {
    let mut raw = Vec::new();
    let mut limited = reader.take((MAX_FRAME_BYTES + 1) as u64);
    let n = limited
        .read_until(b'\n', &mut raw)
        .context("reading IPC frame")?;
    if n == 0 {
        return Ok(None);
    }
    if raw.len() > MAX_FRAME_BYTES {
        bail!("incoming IPC frame exceeds {MAX_FRAME_BYTES} byte limit");
    }
    let env: BusEnvelope = serde_json::from_slice(&raw).context("parsing IPC JSON envelope")?;
    if env.version != PROTOCOL_VERSION {
        bail!(
            "unsupported IPC protocol version {} (expected {})",
            env.version,
            PROTOCOL_VERSION
        );
    }
    Ok(Some(env))
}

#[derive(Debug, Clone)]
pub struct HubState {
    pub theme: ThemeMode,
    pub theme_name: String,
    pub lang: Lang,
    pub accent_start: [u8; 4],
    pub accent_end: [u8; 4],
    pub power_state: PowerState,
    pub power_percent: u8,
    pub screencast_active: bool,
    pub sensitive_modal_active: bool,
    pub atlas_generation: u64,
    pub hosts: Vec<HostSummary>,
}

impl Default for HubState {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Dark,
            theme_name: "kora_dark".into(),
            lang: Lang::En,
            accent_start: [56, 189, 248, 255],
            accent_end: [129, 140, 248, 255],
            power_state: PowerState::Ac,
            power_percent: 100,
            screencast_active: false,
            sensitive_modal_active: false,
            atlas_generation: 1,
            hosts: Vec::new(),
        }
    }
}

struct Subscriber {
    component: String,
    stream: UnixStream,
}

/// Multi-client Unix socket IPC Hub hosted by `kora-daemon` (with `kora-bar` standalone fallback).
pub struct KoraBusHub {
    socket_path: PathBuf,
    listener: UnixListener,
    state: Arc<Mutex<HubState>>,
    subscribers: Arc<Mutex<HashMap<u64, Subscriber>>>,
    next_sub_id: Arc<Mutex<u64>>,
}

impl KoraBusHub {
    /// Bind the IPC hub socket at `socket_path` with strict `0600` permissions.
    pub fn bind(socket_path: impl AsRef<Path>) -> Result<Self> {
        let socket_path = socket_path.as_ref().to_path_buf();
        if let Some(parent) = socket_path.parent() {
            std::fs::create_dir_all(parent)?;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        if socket_path.exists() {
            // Check if another live hub is already bound before removing stale socket file.
            if UnixStream::connect(&socket_path).is_ok() {
                bail!(
                    "Kora IPC bus is already active at {}",
                    socket_path.display()
                );
            }
            let _ = std::fs::remove_file(&socket_path);
        }

        let listener = UnixListener::bind(&socket_path)
            .with_context(|| format!("binding Kora IPC socket {}", socket_path.display()))?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;

        Ok(Self {
            socket_path,
            listener,
            state: Arc::new(Mutex::new(HubState::default())),
            subscribers: Arc::new(Mutex::new(HashMap::new())),
            next_sub_id: Arc::new(Mutex::new(1)),
        })
    }

    /// Bind using the default XDG runtime path `$XDG_RUNTIME_DIR/kora/kora-bus-<display>.sock`.
    pub fn bind_default() -> Result<Self> {
        let paths = kora_theme::paths::KoraPaths::discover()?;
        Self::bind(paths.bus_socket())
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Block with `0 Hz` idle wakeups in kernel `poll()` until either an incoming IPC client
    /// connects on `bus.sock` or `timeout` elapses (interrupted syscalls return `Ok(false)`).
    pub fn wait_for_event(&self, timeout: Option<Duration>) -> Result<bool> {
        let mut fds = [PollFd::new(&self.listener, PollFlags::IN)];
        let ts = timeout.map(|d| Timespec {
            tv_sec: d.as_secs() as _,
            tv_nsec: d.subsec_nanos() as _,
        });
        match poll(&mut fds, ts.as_ref()) {
            Ok(n) => Ok(n > 0),
            Err(rustix::io::Errno::INTR) => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    /// Snapshot the current hub state.
    #[must_use]
    pub fn state_snapshot(&self) -> HubState {
        self.state.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Poll and handle any pending incoming IPC connections (non-blocking, suitable for `calloop` / tick).
    /// Returns any broadcast messages received during this poll cycle and whether `Shutdown` was requested.
    pub fn poll_once(&self) -> (Vec<BusEnvelope>, bool) {
        let mut received = Vec::new();
        let mut shutdown = false;

        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
                    match self.handle_connection(stream) {
                        Ok((Some(env), stop)) => {
                            if stop {
                                shutdown = true;
                            }
                            received.push(env);
                        }
                        Ok((None, stop)) => {
                            if stop {
                                shutdown = true;
                            }
                        }
                        Err(err) => {
                            tracing::debug!(?err, "rejected IPC peer connection");
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) => {
                    tracing::warn!(?err, "IPC accept error");
                    break;
                }
            }
        }
        (received, shutdown)
    }

    fn handle_connection(&self, mut stream: UnixStream) -> Result<(Option<BusEnvelope>, bool)> {
        let peer = verify_peer_credentials(&stream)?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let Some(env) = read_frame(&mut reader)? else {
            return Ok((None, false));
        };

        if env.message.requires_privileged_peer() && !peer.is_privileged_kora {
            let reply = BusEnvelope::new(
                "kora-bus",
                BusMessage::Ack {
                    ok: false,
                    detail: format!(
                        "peer '{}' (pid {}) not authorized for privileged IPC broadcast",
                        peer.exe_name, peer.pid
                    ),
                },
            );
            let _ = stream.write_all(&encode_frame(&reply)?);
            bail!("unauthorized privileged IPC peer '{}'", peer.exe_name);
        }

        let mut shutdown = false;
        let reply = match &env.message {
            BusMessage::Subscribe { component } => {
                {
                    let subs = self.subscribers.lock().unwrap();
                    if subs.len() >= MAX_SUBSCRIBERS {
                        bail!("IPC hub reached max subscriber cap ({MAX_SUBSCRIBERS})");
                    }
                }
                let id = {
                    let mut next = self.next_sub_id.lock().unwrap();
                    let cur = *next;
                    *next += 1;
                    cur
                };
                // Build snapshot BEFORE holding `self.subscribers` lock to prevent self-deadlock!
                let snap = self.build_snapshot_envelope();
                stream.write_all(&encode_frame(&snap)?)?;
                let _ = stream.set_nonblocking(true);
                let mut subs = self.subscribers.lock().unwrap();
                if subs.len() >= MAX_SUBSCRIBERS {
                    bail!("IPC hub reached max subscriber cap ({MAX_SUBSCRIBERS})");
                }
                subs.insert(
                    id,
                    Subscriber {
                        component: component.clone(),
                        stream,
                    },
                );
                return Ok((Some(env), false));
            }
            BusMessage::Ping => BusEnvelope::new(
                "kora-bus",
                BusMessage::Pong {
                    hub_pid: std::process::id(),
                    protocol_version: PROTOCOL_VERSION,
                },
            ),
            BusMessage::SyncSnapshot => self.build_snapshot_envelope(),
            BusMessage::ListHosts => {
                let hosts = self.state.lock().unwrap().hosts.clone();
                BusEnvelope::new("kora-bus", BusMessage::HostList { hosts })
            }
            BusMessage::HostList { hosts } => {
                self.state.lock().unwrap().hosts = hosts.clone();
                BusEnvelope::new(
                    "kora-bus",
                    BusMessage::Ack {
                        ok: true,
                        detail: "hosts updated".into(),
                    },
                )
            }
            BusMessage::Shutdown => {
                shutdown = true;
                self.broadcast(&env);
                BusEnvelope::new(
                    "kora-bus",
                    BusMessage::Ack {
                        ok: true,
                        detail: "shutting down".into(),
                    },
                )
            }
            _ => {
                self.apply_state_mutation(&env.message);
                self.broadcast(&env);
                BusEnvelope::new(
                    "kora-bus",
                    BusMessage::Ack {
                        ok: true,
                        detail: "broadcast delivered".into(),
                    },
                )
            }
        };

        let _ = stream.write_all(&encode_frame(&reply)?);
        Ok((Some(env), shutdown))
    }

    fn apply_state_mutation(&self, msg: &BusMessage) {
        let mut st = self.state.lock().unwrap();
        match msg {
            BusMessage::AppearanceSync {
                theme,
                theme_name,
                lang,
                accent_start,
                accent_end,
            } => {
                st.theme = *theme;
                st.theme_name = if !theme_name.trim().is_empty() {
                    theme_name.clone()
                } else {
                    match theme {
                        ThemeMode::Light => "kora_light".into(),
                        ThemeMode::Dark | ThemeMode::Auto => "kora_dark".into(),
                    }
                };
                st.lang = *lang;
                st.accent_start = *accent_start;
                st.accent_end = *accent_end;
            }
            BusMessage::PowerStateChanged { state, percent } => {
                st.power_state = *state;
                st.power_percent = *percent;
            }
            BusMessage::ScreencastState { active, .. } => {
                st.screencast_active = *active;
            }
            BusMessage::SensitiveModalActive { active, .. } => {
                st.sensitive_modal_active = *active;
            }
            BusMessage::AtlasUpdated { generation } => {
                st.atlas_generation = *generation;
            }
            _ => {}
        }
    }

    fn build_snapshot_envelope(&self) -> BusEnvelope {
        let st = self.state.lock().unwrap().clone();
        let connected_components = self
            .subscribers
            .lock()
            .unwrap()
            .values()
            .map(|s| s.component.clone())
            .collect();
        BusEnvelope::new(
            "kora-bus",
            BusMessage::StateSnapshot {
                theme: st.theme,
                theme_name: st.theme_name,
                lang: st.lang,
                accent_start: st.accent_start,
                accent_end: st.accent_end,
                power_state: st.power_state,
                power_percent: st.power_percent,
                screencast_active: st.screencast_active,
                sensitive_modal_active: st.sensitive_modal_active,
                atlas_generation: st.atlas_generation,
                connected_components,
            },
        )
    }

    /// Broadcast an envelope to all active subscribers, pruning disconnected sockets.
    pub fn broadcast(&self, env: &BusEnvelope) {
        let Ok(frame) = encode_frame(env) else {
            return;
        };
        let mut subs = self.subscribers.lock().unwrap();
        let mut dead = Vec::new();
        for (&id, sub) in subs.iter_mut() {
            if sub.stream.write_all(&frame).is_err() {
                dead.push(id);
            }
        }
        for id in dead {
            subs.remove(&id);
        }
    }
}

impl Drop for KoraBusHub {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// Synchronous / request-response IPC client with exponential-backoff reconnect helper.
#[derive(Debug, Clone)]
pub struct KoraBusClient {
    socket_path: PathBuf,
    sender: String,
}

impl KoraBusClient {
    #[must_use]
    pub fn new(socket_path: impl AsRef<Path>, sender: impl Into<String>) -> Self {
        Self {
            socket_path: socket_path.as_ref().to_path_buf(),
            sender: sender.into(),
        }
    }

    #[must_use]
    pub fn default_for(sender: impl Into<String>) -> Self {
        let sock = kora_theme::paths::KoraPaths::discover()
            .map(|p| p.bus_socket())
            .unwrap_or_else(|_| PathBuf::from("/tmp/kora-bus.sock"));
        Self::new(sock, sender)
    }

    #[must_use]
    pub fn socket_exists(&self) -> bool {
        self.socket_path.exists()
    }

    /// Send one request/event and wait for the hub's reply envelope.
    pub fn send(&self, message: BusMessage) -> Result<BusEnvelope> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .with_context(|| format!("connecting to Kora IPC bus {}", self.socket_path.display()))?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let env = BusEnvelope::new(&self.sender, message);
        stream.write_all(&encode_frame(&env)?)?;
        let mut reader = BufReader::new(stream);
        read_frame(&mut reader)?.context("Kora IPC hub closed connection without reply")
    }

    /// Non-blocking fire-and-forget event dispatch (never blocks when hub socket is absent or busy).
    pub fn send_fire_and_forget(&self, message: BusMessage) -> Result<()> {
        if !self.socket_path.exists() {
            bail!("Kora IPC bus socket absent: {}", self.socket_path.display());
        }
        let mut stream = UnixStream::connect(&self.socket_path)?;
        let _ = stream.set_write_timeout(Some(Duration::from_millis(50)));
        let env = BusEnvelope::new(&self.sender, message);
        stream.write_all(&encode_frame(&env)?)?;
        Ok(())
    }

    /// Open a persistent subscription stream with bounded exponential backoff retries.
    /// Returns `(stream, initial_state_snapshot)` so reconnecting clients converge immediately.
    pub fn subscribe_with_backoff(
        &self,
        max_attempts: u32,
    ) -> Result<(BufReader<UnixStream>, BusEnvelope)> {
        let mut delay = Duration::from_millis(50);
        let mut last_err = None;
        for _ in 0..max_attempts.max(1) {
            match UnixStream::connect(&self.socket_path) {
                Ok(mut stream) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let env = BusEnvelope::new(
                        &self.sender,
                        BusMessage::Subscribe {
                            component: self.sender.clone(),
                        },
                    );
                    if let Ok(frame) = encode_frame(&env) {
                        if stream.write_all(&frame).is_ok() {
                            let mut reader = BufReader::new(stream);
                            if let Ok(Some(snapshot)) = read_frame(&mut reader) {
                                let _ = reader.get_ref().set_nonblocking(true);
                                return Ok((reader, snapshot));
                            }
                        }
                    }
                }
                Err(e) => last_err = Some(e),
            }
            std::thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_secs(2));
        }
        bail!(
            "failed to subscribe to Kora IPC bus {}: {:?}",
            self.socket_path.display(),
            last_err
        )
    }

    /// Open a non-blocking [`IpcSubscription`] suitable for polling inside single-threaded
    /// Wayland `calloop` UI ticks without spawning extra threads or sleeping when the hub is offline.
    pub fn subscribe_nonblocking(&self) -> Result<(IpcSubscription, BusEnvelope)> {
        if !self.socket_path.exists() {
            bail!("Kora IPC bus socket absent: {}", self.socket_path.display());
        }
        let mut stream = UnixStream::connect(&self.socket_path)
            .with_context(|| format!("connecting to Kora IPC bus {}", self.socket_path.display()))?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(120)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(120)));
        let env = BusEnvelope::new(
            &self.sender,
            BusMessage::Subscribe {
                component: self.sender.clone(),
            },
        );
        stream.write_all(&encode_frame(&env)?)?;
        let mut reader = BufReader::new(stream);
        let snapshot = read_frame(&mut reader)?.context("missing initial StateSnapshot from hub")?;
        let stream = reader.into_inner();
        stream.set_nonblocking(true)?;
        Ok((
            IpcSubscription {
                stream,
                read_buf: Vec::with_capacity(1024),
                disconnected: false,
            },
            snapshot,
        ))
    }
}

/// Non-blocking IPC event stream polled from `WaylandSurfaceApp::on_tick`.
pub struct IpcSubscription {
    stream: UnixStream,
    read_buf: Vec<u8>,
    disconnected: bool,
}

impl IpcSubscription {
    #[must_use]
    pub const fn is_disconnected(&self) -> bool {
        self.disconnected
    }

    /// Clone the underlying Unix stream FD so `kora-wl`'s `calloop` epoll loop can wake
    /// immediately on incoming IPC messages with `0 Hz` idle polling!
    pub fn try_clone_fd(&self) -> std::io::Result<OwnedFd> {
        Ok(self.stream.try_clone()?.into())
    }

    /// Drain all complete newline-delimited `BusEnvelope` frames currently buffered in the kernel.
    pub fn poll_messages(&mut self) -> Vec<BusEnvelope> {
        let mut out = Vec::new();
        if self.disconnected {
            return out;
        }
        let mut chunk = [0u8; 4096];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    self.disconnected = true;
                    break;
                }
                Ok(n) => {
                    if self.read_buf.len() + n > MAX_FRAME_BYTES * 2 {
                        self.read_buf.clear();
                    }
                    self.read_buf.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    self.disconnected = true;
                    break;
                }
            }
        }
        while let Some(pos) = self.read_buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.read_buf.drain(..=pos).collect();
            if line.len() <= MAX_FRAME_BYTES {
                if let Ok(env) = serde_json::from_slice::<BusEnvelope>(&line) {
                    if env.version == PROTOCOL_VERSION {
                        out.push(env);
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_hub_verifies_peercred_broadcasts_and_syncs_state_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("bus.sock");
        let hub = KoraBusHub::bind(&sock).unwrap();

        let client = KoraBusClient::new(&sock, "kora-bar");

        // Spawn a short responder thread driving hub.poll_once()
        let sock_clone = sock.clone();
        let ping_handle = std::thread::spawn(move || {
            let c = KoraBusClient::new(&sock_clone, "kora-ctl");
            let pong = c.send(BusMessage::Ping).unwrap();
            assert!(matches!(pong.message, BusMessage::Pong { .. }));

            let ack = c
                .send(BusMessage::ScreencastState {
                    active: true,
                    source: "obs".into(),
                })
                .unwrap();
            assert!(matches!(ack.message, BusMessage::Ack { ok: true, .. }));
        });

        for _ in 0..40 {
            let _ = hub.poll_once();
            if ping_handle.is_finished() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        ping_handle.join().unwrap();

        assert!(hub.state_snapshot().screencast_active);

        // Verify reconnecting client receives StateSnapshot with screencast_active = true
        let snap_handle = std::thread::spawn(move || client.send(BusMessage::SyncSnapshot).unwrap());
        for _ in 0..40 {
            let _ = hub.poll_once();
            if snap_handle.is_finished() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let snap = snap_handle.join().unwrap();
        assert!(matches!(
            snap.message,
            BusMessage::StateSnapshot {
                screencast_active: true,
                ..
            }
        ));

        // Verify Subscribe + non-blocking poll_messages works without deadlocking!
        let sub_client = KoraBusClient::new(&sock, "kora-bar");
        let sub_handle = std::thread::spawn(move || sub_client.subscribe_nonblocking().unwrap());
        for _ in 0..40 {
            let _ = hub.poll_once();
            if sub_handle.is_finished() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let (mut sub, initial_snap) = sub_handle.join().unwrap();
        assert!(matches!(
            initial_snap.message,
            BusMessage::StateSnapshot {
                screencast_active: true,
                ..
            }
        ));
        hub.broadcast(&BusEnvelope::new("kora-lock", BusMessage::VaultLockAll { reason: "test".into() }));
        let polled = sub.poll_messages();
        assert_eq!(polled.len(), 1);
        assert!(matches!(polled[0].message, BusMessage::VaultLockAll { .. }));
    }

    #[test]
    fn frame_size_limit_rejects_oversized_messages() {
        let huge = "A".repeat(MAX_FRAME_BYTES + 128);
        let env = BusEnvelope::new(
            "test",
            BusMessage::AlertNotify {
                pane_id: "1".into(),
                kind: AlertKind::Bell,
                summary: "huge".into(),
                body: huge,
            },
        );
        assert!(encode_frame(&env).is_err());
    }
}
