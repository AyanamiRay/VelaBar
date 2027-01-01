//! Lightweight, non-crashing Linux system telemetry for taskbar applets & rich popups.
//!
//! Reads directly from `/proc` and `/sys` plus cached single-probe audio backend
//! detection (`wpctl` / `pactl` / `amixer`). Includes `TelemetryWorker` so the
//! UI main thread NEVER blocks on external audio command forks.
//!
//! v0.3.0 upgrades:
//! - Rolling 30-sample CPU & RAM sparkline history
//! - On-demand Top 5 process sampling (`/proc/[pid]`) ONLY when SysMonPopup is open (0 idle CPU!)
//! - Live network IPv4, Wi-Fi SSID, and RX/TX KB/s throughput from `/proc/net/dev`
//! - Interactive audio sink listing, absolute volume setter (`0..=150%`), and default sink switcher

use std::collections::{HashMap, VecDeque};
use std::net::UdpSocket;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const HISTORY_CAPACITY: usize = 30;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessUsage {
    pub pid: u32,
    pub name: String,
    pub cpu_percent: f32,
    pub mem_mb: f32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioSink {
    pub id: String,
    pub name: String,
    pub active: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub cpu_percent: f32,
    pub mem_percent: f32,
    pub mem_used_gib: f32,
    pub mem_total_gib: f32,
    pub battery: Option<BatteryInfo>,
    pub network: NetworkInfo,
    pub volume: Option<VolumeInfo>,
    pub uptime_secs: u64,
    #[serde(default)]
    pub cpu_history: Vec<f32>,
    #[serde(default)]
    pub mem_history: Vec<f32>,
    #[serde(default)]
    pub top_processes: Vec<ProcessUsage>,
    #[serde(default)]
    pub audio_sinks: Vec<AudioSink>,
}

impl TelemetrySnapshot {
    /// True when everything rendered on the main taskbar bar is visually identical
    /// (avoids wasted full-bar repaints & X11 blits when only popup details changed).
    #[must_use]
    pub fn visually_eq(&self, other: &Self) -> bool {
        (self.cpu_percent.round() as i32 == other.cpu_percent.round() as i32)
            && (self.mem_percent.round() as i32 == other.mem_percent.round() as i32)
            && self.battery == other.battery
            && self.network.bar_eq(&other.network)
            && self.volume == other.volume
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatteryInfo {
    pub percent: u8,
    pub charging: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NetworkInfo {
    pub connected: bool,
    pub kind: NetworkKind,
    pub interface: String,
    #[serde(default)]
    pub ipv4: Option<String>,
    #[serde(default)]
    pub ssid: Option<String>,
    #[serde(default)]
    pub rx_kbps: f32,
    #[serde(default)]
    pub tx_kbps: f32,
}

impl NetworkInfo {
    #[must_use]
    pub fn bar_eq(&self, other: &Self) -> bool {
        self.connected == other.connected
            && self.kind == other.kind
            && self.interface == other.interface
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkKind {
    Wifi,
    Ethernet,
    #[default]
    Offline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub percent: u8,
    pub muted: bool,
}

/// Detected audio control backend (probed ONCE at startup so we never spam `fork/exec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioBackend {
    WirePlumber,
    PulseAudio,
    Alsa,
    None,
}

impl AudioBackend {
    #[must_use]
    pub fn detect() -> Self {
        if command_exists("wpctl") && sample_volume_with(Self::WirePlumber).is_some() {
            Self::WirePlumber
        } else if command_exists("pactl") && sample_volume_with(Self::PulseAudio).is_some() {
            Self::PulseAudio
        } else if command_exists("amixer") && sample_volume_with(Self::Alsa).is_some() {
            Self::Alsa
        } else {
            Self::None
        }
    }
}

/// Stateful sampler that tracks previous `/proc/stat` ticks, net byte deltas, and sparklines.
#[derive(Debug)]
pub struct TelemetrySampler {
    prev_cpu: Option<(u64, u64)>,
    prev_net: Option<(String, u64, u64, Instant)>,
    prev_proc_ticks: HashMap<u32, u64>,
    prev_proc_total: u64,
    cpu_history: VecDeque<f32>,
    mem_history: VecDeque<f32>,
    audio_backend: AudioBackend,
    last_volume: Option<VolumeInfo>,
    last_sinks: Vec<AudioSink>,
}

impl Default for TelemetrySampler {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetrySampler {
    #[must_use]
    pub fn new() -> Self {
        Self {
            prev_cpu: None,
            prev_net: None,
            prev_proc_ticks: HashMap::new(),
            prev_proc_total: 0,
            cpu_history: VecDeque::with_capacity(HISTORY_CAPACITY),
            mem_history: VecDeque::with_capacity(HISTORY_CAPACITY),
            audio_backend: AudioBackend::detect(),
            last_volume: None,
            last_sinks: Vec::new(),
        }
    }

    #[must_use]
    pub fn audio_backend(&self) -> AudioBackend {
        self.audio_backend
    }

    pub fn sample(&mut self, include_volume: bool) -> TelemetrySnapshot {
        self.sample_inner(include_volume, true, false)
    }

    /// Sample `/proc` and `/sys` without running external audio commands (keeps cached volume).
    pub fn sample_fast(&mut self, include_volume: bool) -> TelemetrySnapshot {
        self.sample_inner(include_volume, false, false)
    }

    pub fn sample_detailed(
        &mut self,
        include_volume: bool,
        poll_audio: bool,
        include_processes: bool,
    ) -> TelemetrySnapshot {
        self.sample_inner(include_volume, poll_audio, include_processes)
    }

    pub fn refresh_sinks(&mut self) {
        self.last_sinks = list_audio_sinks(self.audio_backend);
    }

    fn sample_inner(
        &mut self,
        include_volume: bool,
        poll_audio: bool,
        include_processes: bool,
    ) -> TelemetrySnapshot {
        let (cpu_percent, total_cpu_ticks) = self.sample_cpu();
        let (mem_percent, mem_used_gib, mem_total_gib) = sample_memory();
        let battery = sample_battery();
        let network = self.sample_network_with_rates(include_processes);
        let volume = if include_volume {
            if poll_audio {
                self.last_volume = sample_volume_with(self.audio_backend);
            }
            self.last_volume
        } else {
            None
        };
        let uptime_secs = sample_uptime();

        if self.cpu_history.len() >= HISTORY_CAPACITY {
            self.cpu_history.pop_front();
        }
        self.cpu_history.push_back(cpu_percent);
        if self.mem_history.len() >= HISTORY_CAPACITY {
            self.mem_history.pop_front();
        }
        self.mem_history.push_back(mem_percent);

        let top_processes = if include_processes {
            self.sample_top_processes(total_cpu_ticks)
        } else {
            Vec::new()
        };

        TelemetrySnapshot {
            cpu_percent,
            mem_percent,
            mem_used_gib,
            mem_total_gib,
            battery,
            network,
            volume,
            uptime_secs,
            cpu_history: self.cpu_history.iter().copied().collect(),
            mem_history: self.mem_history.iter().copied().collect(),
            top_processes,
            audio_sinks: self.last_sinks.clone(),
        }
    }

    fn sample_cpu(&mut self) -> (f32, u64) {
        let Ok(raw) = std::fs::read_to_string("/proc/stat") else {
            return (0.0, 0);
        };
        let Some((idle, total)) = parse_proc_stat(&raw) else {
            return (0.0, 0);
        };
        let pct = if let Some((prev_idle, prev_total)) = self.prev_cpu {
            let dt = total.saturating_sub(prev_total);
            let di = idle.saturating_sub(prev_idle);
            if dt > 0 {
                ((dt.saturating_sub(di)) as f32 / dt as f32 * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            }
        } else {
            0.0
        };
        self.prev_cpu = Some((idle, total));
        (pct, total)
    }

    fn sample_network_with_rates(&mut self, fetch_ssid: bool) -> NetworkInfo {
        let mut info = sample_network();
        if !info.connected {
            self.prev_net = None;
            return info;
        }
        info.ipv4 = detect_local_ipv4();
        if fetch_ssid && info.kind == NetworkKind::Wifi {
            info.ssid = detect_wifi_ssid(&info.interface);
        }
        if let Some((rx, tx)) = read_net_dev_bytes(&info.interface) {
            let now = Instant::now();
            if let Some((prev_if, prev_rx, prev_tx, prev_t)) = &self.prev_net {
                let dt = now.duration_since(*prev_t).as_secs_f32();
                if prev_if == &info.interface && dt > 0.05 {
                    info.rx_kbps = rx.saturating_sub(*prev_rx) as f32 / 1024.0 / dt;
                    info.tx_kbps = tx.saturating_sub(*prev_tx) as f32 / 1024.0 / dt;
                }
            }
            self.prev_net = Some((info.interface.clone(), rx, tx, now));
        }
        info
    }

    fn sample_top_processes(&mut self, total_cpu_ticks: u64) -> Vec<ProcessUsage> {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let total_delta = total_cpu_ticks.saturating_sub(self.prev_proc_total).max(1);
        let page_kb = 4.0f32;
        let mut next_ticks = HashMap::new();
        let mut procs = Vec::new();

        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let stat_path = entry.path().join("stat");
            let Ok(stat) = std::fs::read_to_string(stat_path) else {
                continue;
            };
            let Some((name, proc_ticks, rss_pages)) = parse_proc_pid_stat(&stat) else {
                continue;
            };
            next_ticks.insert(pid, proc_ticks);
            let prev = self.prev_proc_ticks.get(&pid).copied().unwrap_or(proc_ticks);
            let cpu_pct = if self.prev_proc_total > 0 {
                (proc_ticks.saturating_sub(prev) as f32 / total_delta as f32 * 100.0)
                    .clamp(0.0, 100.0)
            } else {
                0.0
            };
            let mem_mb = (rss_pages as f32 * page_kb) / 1024.0;
            procs.push(ProcessUsage {
                pid,
                name,
                cpu_percent: cpu_pct,
                mem_mb,
            });
        }

        self.prev_proc_ticks = next_ticks;
        self.prev_proc_total = total_cpu_ticks;

        procs.sort_by(|a, b| {
            let sa = a.cpu_percent * 10.0 + a.mem_mb * 0.05;
            let sb = b.cpu_percent * 10.0 + b.mem_mb * 0.05;
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
        });
        procs.truncate(5);
        procs
    }
}

enum WorkerCmd {
    AdjustVolume(i8),
    SetVolume(u8),
    ToggleMute,
    SetDefaultSink(String),
    RefreshSinks,
    SetIncludeVolume(bool),
    SetDetailedMode(bool),
    Stop,
}

/// Asynchronous background telemetry worker — keeps the X11 UI thread 100% non-blocking!
pub struct TelemetryWorker {
    latest: Arc<Mutex<TelemetrySnapshot>>,
    generation: Arc<AtomicU64>,
    detail_generation: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    tx: mpsc::Sender<WorkerCmd>,
}

impl TelemetryWorker {
    #[must_use]
    pub fn start(include_volume: bool) -> Self {
        let mut sampler = TelemetrySampler::new();
        let initial = sampler.sample(include_volume);
        let latest = Arc::new(Mutex::new(initial));
        let generation = Arc::new(AtomicU64::new(1));
        let detail_generation = Arc::new(AtomicU64::new(1));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<WorkerCmd>();

        let latest_bg = Arc::clone(&latest);
        let gen_bg = Arc::clone(&generation);
        let dgen_bg = Arc::clone(&detail_generation);
        let stop_bg = Arc::clone(&stop);

        let _ = std::thread::Builder::new()
            .name("sp-telemetry".into())
            .spawn(move || {
                let mut inc_vol = include_volume;
                let mut detailed = false;
                let mut last_vol_poll = Instant::now();
                let mut last_sys_poll = Instant::now();

                while !stop_bg.load(Ordering::Relaxed) {
                    let wait = Duration::from_millis(if detailed { 250 } else { 500 });
                    match rx.recv_timeout(wait) {
                        Ok(WorkerCmd::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Ok(WorkerCmd::SetIncludeVolume(v)) => {
                            inc_vol = v;
                            let snap = sampler.sample_detailed(inc_vol, true, detailed);
                            publish(&latest_bg, &gen_bg, &dgen_bg, snap);
                            last_vol_poll = Instant::now();
                            last_sys_poll = Instant::now();
                            continue;
                        }
                        Ok(WorkerCmd::SetDetailedMode(d)) => {
                            detailed = d;
                            if detailed {
                                let snap = sampler.sample_detailed(inc_vol, false, true);
                                publish(&latest_bg, &gen_bg, &dgen_bg, snap);
                                last_sys_poll = Instant::now();
                            }
                            continue;
                        }
                        Ok(WorkerCmd::RefreshSinks) => {
                            sampler.refresh_sinks();
                            let snap = sampler.sample_detailed(inc_vol, true, detailed);
                            publish(&latest_bg, &gen_bg, &dgen_bg, snap);
                            last_vol_poll = Instant::now();
                            continue;
                        }
                        Ok(WorkerCmd::AdjustVolume(delta)) => {
                            adjust_volume_with(sampler.audio_backend(), delta);
                            let snap = sampler.sample_detailed(inc_vol, true, detailed);
                            publish(&latest_bg, &gen_bg, &dgen_bg, snap);
                            last_vol_poll = Instant::now();
                            continue;
                        }
                        Ok(WorkerCmd::SetVolume(pct)) => {
                            set_volume_with(sampler.audio_backend(), pct);
                            let snap = sampler.sample_detailed(inc_vol, true, detailed);
                            publish(&latest_bg, &gen_bg, &dgen_bg, snap);
                            last_vol_poll = Instant::now();
                            continue;
                        }
                        Ok(WorkerCmd::ToggleMute) => {
                            toggle_mute_with(sampler.audio_backend());
                            let snap = sampler.sample_detailed(inc_vol, true, detailed);
                            publish(&latest_bg, &gen_bg, &dgen_bg, snap);
                            last_vol_poll = Instant::now();
                            continue;
                        }
                        Ok(WorkerCmd::SetDefaultSink(id)) => {
                            set_default_sink_with(sampler.audio_backend(), &id);
                            sampler.refresh_sinks();
                            let snap = sampler.sample_detailed(inc_vol, true, detailed);
                            publish(&latest_bg, &gen_bg, &dgen_bg, snap);
                            last_vol_poll = Instant::now();
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }

                    let cadence = if detailed {
                        Duration::from_secs(1)
                    } else {
                        Duration::from_secs(2)
                    };
                    if last_sys_poll.elapsed() >= cadence {
                        last_sys_poll = Instant::now();
                        let poll_vol = inc_vol && last_vol_poll.elapsed() >= Duration::from_secs(4);
                        if poll_vol {
                            last_vol_poll = Instant::now();
                        }
                        let snap = sampler.sample_detailed(inc_vol, poll_vol, detailed);
                        publish(&latest_bg, &gen_bg, &dgen_bg, snap);
                    }
                }
            });

        Self {
            latest,
            generation,
            detail_generation,
            stop,
            tx,
        }
    }

    /// Generation incremented only when taskbar-visible telemetry changes.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Generation incremented on every sample (for live sparklines/network/audio popups).
    #[must_use]
    pub fn detail_generation(&self) -> u64 {
        self.detail_generation.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn snapshot(&self) -> TelemetrySnapshot {
        self.latest.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn set_include_volume(&self, include: bool) {
        let _ = self.tx.send(WorkerCmd::SetIncludeVolume(include));
    }

    pub fn set_detailed_mode(&self, detailed: bool) {
        let _ = self.tx.send(WorkerCmd::SetDetailedMode(detailed));
    }

    pub fn refresh_audio_sinks(&self) {
        let _ = self.tx.send(WorkerCmd::RefreshSinks);
    }

    pub fn adjust_volume(&self, delta_percent: i8) {
        let _ = self.tx.send(WorkerCmd::AdjustVolume(delta_percent));
    }

    pub fn set_volume(&self, percent: u8) {
        let _ = self.tx.send(WorkerCmd::SetVolume(percent.min(150)));
    }

    pub fn toggle_mute(&self) {
        let _ = self.tx.send(WorkerCmd::ToggleMute);
    }

    pub fn set_default_sink(&self, id: String) {
        let _ = self.tx.send(WorkerCmd::SetDefaultSink(id));
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.tx.send(WorkerCmd::Stop);
    }
}

impl Drop for TelemetryWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn publish(
    latest: &Mutex<TelemetrySnapshot>,
    generation: &AtomicU64,
    detail_generation: &AtomicU64,
    snap: TelemetrySnapshot,
) {
    if let Ok(mut guard) = latest.lock() {
        let bar_changed = !guard.visually_eq(&snap) || guard.uptime_secs / 60 != snap.uptime_secs / 60;
        *guard = snap;
        if bar_changed {
            generation.fetch_add(1, Ordering::Release);
        }
        detail_generation.fetch_add(1, Ordering::Release);
    }
}

/// Parse the first `cpu ...` line of `/proc/stat` into `(idle_ticks, total_ticks)`.
#[must_use]
pub fn parse_proc_stat(content: &str) -> Option<(u64, u64)> {
    let line = content.lines().find(|l| l.starts_with("cpu "))?;
    let vals: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|t| t.parse().ok())
        .collect();
    if vals.len() < 4 {
        return None;
    }
    let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
    let total: u64 = vals.iter().sum();
    Some((idle, total))
}

/// Parse `/proc/[pid]/stat` into `(comm, utime+stime, rss_pages)`.
#[must_use]
pub fn parse_proc_pid_stat(content: &str) -> Option<(String, u64, u64)> {
    let lparen = content.find('(')?;
    let rparen = content.rfind(')')?;
    if rparen <= lparen {
        return None;
    }
    let name = content[lparen + 1..rparen].to_string();
    let rest: Vec<&str> = content[rparen + 1..].split_whitespace().collect();
    // Fields after `(comm)`: index 0=state, 11=utime, 12=stime, 21=rss
    let utime: u64 = rest.get(11)?.parse().ok()?;
    let stime: u64 = rest.get(12)?.parse().ok()?;
    let rss: u64 = rest.get(21)?.parse().ok()?;
    Some((name, utime.saturating_add(stime), rss))
}

/// Parse `/proc/meminfo` into `(used_percent, used_gib, total_gib)`.
#[must_use]
pub fn parse_meminfo(content: &str) -> (f32, f32, f32) {
    let mut total_kb: u64 = 0;
    let mut avail_kb: u64 = 0;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        }
    }
    if total_kb == 0 {
        return (0.0, 0.0, 0.0);
    }
    let used_kb = total_kb.saturating_sub(avail_kb);
    let pct = (used_kb as f32 / total_kb as f32 * 100.0).clamp(0.0, 100.0);
    let gib = 1024.0 * 1024.0;
    (pct, used_kb as f32 / gib, total_kb as f32 / gib)
}

fn sample_memory() -> (f32, f32, f32) {
    std::fs::read_to_string("/proc/meminfo")
        .map(|s| parse_meminfo(&s))
        .unwrap_or((0.0, 0.0, 0.0))
}

fn sample_uptime() -> u64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .map(|v| v.max(0.0) as u64)
        .unwrap_or(0)
}

fn sample_battery() -> Option<BatteryInfo> {
    let root = Path::new("/sys/class/power_supply");
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let dir = entry.path();
        let kind = std::fs::read_to_string(dir.join("type")).unwrap_or_default();
        if kind.trim() != "Battery" {
            continue;
        }
        let cap = std::fs::read_to_string(dir.join("capacity"))
            .ok()
            .and_then(|s| s.trim().parse::<u8>().ok())?;
        let status = std::fs::read_to_string(dir.join("status")).unwrap_or_default();
        let charging = matches!(status.trim(), "Charging" | "Full");
        return Some(BatteryInfo {
            percent: cap.min(100),
            charging,
        });
    }
    None
}

fn sample_network() -> NetworkInfo {
    let root = Path::new("/sys/class/net");
    let Ok(entries) = std::fs::read_dir(root) else {
        return NetworkInfo::default();
    };
    let mut ethernet: Option<String> = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "lo"
            || name.starts_with("docker")
            || name.starts_with("br-")
            || name.starts_with("veth")
            || name.starts_with("virbr")
        {
            continue;
        }
        let dir = entry.path();
        let oper = std::fs::read_to_string(dir.join("operstate")).unwrap_or_default();
        if oper.trim() != "up" {
            continue;
        }
        let is_wifi = dir.join("wireless").exists() || name.starts_with("wl");
        if is_wifi {
            return NetworkInfo {
                connected: true,
                kind: NetworkKind::Wifi,
                interface: name,
                ..NetworkInfo::default()
            };
        }
        ethernet = Some(name);
    }
    if let Some(iface) = ethernet {
        return NetworkInfo {
            connected: true,
            kind: NetworkKind::Ethernet,
            interface: iface,
            ..NetworkInfo::default()
        };
    }
    NetworkInfo::default()
}

fn read_net_dev_bytes(iface: &str) -> Option<(u64, u64)> {
    let raw = std::fs::read_to_string("/proc/net/dev").ok()?;
    for line in raw.lines().skip(2) {
        let Some((name_part, stats_part)) = line.split_once(':') else {
            continue;
        };
        if name_part.trim() != iface {
            continue;
        }
        let cols: Vec<&str> = stats_part.split_whitespace().collect();
        let rx: u64 = cols.first()?.parse().ok()?;
        let tx: u64 = cols.get(8)?.parse().ok()?;
        return Some((rx, tx));
    }
    None
}

fn detect_local_ipv4() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("1.1.1.1:80").ok()?;
    let addr = sock.local_addr().ok()?;
    Some(addr.ip().to_string())
}

fn detect_wifi_ssid(iface: &str) -> Option<String> {
    if command_exists("iwgetid") {
        let out = Command::new("iwgetid")
            .args([iface, "-r"])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if out.status.success() {
            let ssid = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !ssid.is_empty() {
                return Some(ssid);
            }
        }
    }
    if command_exists("nmcli") {
        let out = Command::new("nmcli")
            .args(["-t", "-f", "active,ssid", "dev", "wifi"])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if let Some(ssid) = line.strip_prefix("yes:") {
                    if !ssid.trim().is_empty() {
                        return Some(ssid.trim().to_string());
                    }
                }
            }
        }
    }
    None
}

/// Probe current audio sink volume using a known backend (no wasted retries).
#[must_use]
pub fn sample_volume_with(backend: AudioBackend) -> Option<VolumeInfo> {
    match backend {
        AudioBackend::WirePlumber => {
            let out = Command::new("wpctl")
                .args(["get-volume", "@DEFAULT_AUDIO_SINK@"])
                .stderr(Stdio::null())
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| parse_wpctl_volume(&String::from_utf8_lossy(&out.stdout)))?
        }
        AudioBackend::PulseAudio => {
            let out = Command::new("pactl")
                .args(["get-sink-volume", "@DEFAULT_SINK@"])
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let pct = parse_first_percent(&String::from_utf8_lossy(&out.stdout))?;
            let muted = Command::new("pactl")
                .args(["get-sink-mute", "@DEFAULT_SINK@"])
                .stderr(Stdio::null())
                .output()
                .ok()
                .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains("yes"));
            Some(VolumeInfo { percent: pct, muted })
        }
        AudioBackend::Alsa => {
            let out = Command::new("amixer")
                .args(["get", "Master"])
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let text = String::from_utf8_lossy(&out.stdout);
            let pct = parse_first_percent(&text)?;
            let muted = text.contains("[off]");
            Some(VolumeInfo { percent: pct, muted })
        }
        AudioBackend::None => None,
    }
}

/// Legacy single-shot probe across all backends.
#[must_use]
pub fn sample_volume() -> Option<VolumeInfo> {
    sample_volume_with(AudioBackend::detect())
}

pub fn adjust_volume_with(backend: AudioBackend, delta_percent: i8) {
    let abs = delta_percent.unsigned_abs();
    let wp_arg = if delta_percent >= 0 {
        format!("{abs}%+")
    } else {
        format!("{abs}%-")
    };
    let pa_arg = if delta_percent >= 0 {
        format!("+{abs}%")
    } else {
        format!("-{abs}%")
    };
    match backend {
        AudioBackend::WirePlumber => {
            let _ = run_ok("wpctl", &["set-volume", "-l", "1.5", "@DEFAULT_AUDIO_SINK@", &wp_arg]);
        }
        AudioBackend::PulseAudio => {
            let _ = run_ok("pactl", &["set-sink-volume", "@DEFAULT_SINK@", &pa_arg]);
        }
        AudioBackend::Alsa => {
            let _ = run_ok("amixer", &["sset", "Master", &wp_arg]);
        }
        AudioBackend::None => {}
    }
}

pub fn set_volume_with(backend: AudioBackend, percent: u8) {
    let clamped = percent.min(150);
    let pct_str = format!("{clamped}%");
    match backend {
        AudioBackend::WirePlumber => {
            let frac = format!("{:.2}", f32::from(clamped) / 100.0);
            let _ = run_ok("wpctl", &["set-volume", "@DEFAULT_AUDIO_SINK@", &frac]);
        }
        AudioBackend::PulseAudio => {
            let _ = run_ok("pactl", &["set-sink-volume", "@DEFAULT_SINK@", &pct_str]);
        }
        AudioBackend::Alsa => {
            let alsa_pct = format!("{}%", clamped.min(100));
            let _ = run_ok("amixer", &["sset", "Master", &alsa_pct]);
        }
        AudioBackend::None => {}
    }
}

pub fn toggle_mute_with(backend: AudioBackend) {
    match backend {
        AudioBackend::WirePlumber => {
            let _ = run_ok("wpctl", &["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"]);
        }
        AudioBackend::PulseAudio => {
            let _ = run_ok("pactl", &["set-sink-mute", "@DEFAULT_SINK@", "toggle"]);
        }
        AudioBackend::Alsa => {
            let _ = run_ok("amixer", &["sset", "Master", "toggle"]);
        }
        AudioBackend::None => {}
    }
}

/// Enumerate available audio output sinks for the interactive Volume popup.
#[must_use]
pub fn list_audio_sinks(backend: AudioBackend) -> Vec<AudioSink> {
    match backend {
        AudioBackend::WirePlumber => {
            let Ok(out) = Command::new("wpctl")
                .arg("status")
                .stderr(Stdio::null())
                .output()
            else {
                return Vec::new();
            };
            if !out.status.success() {
                return Vec::new();
            }
            parse_wpctl_sinks(&String::from_utf8_lossy(&out.stdout))
        }
        AudioBackend::PulseAudio => {
            let default_name = Command::new("pactl")
                .arg("get-default-sink")
                .stderr(Stdio::null())
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            let Ok(out) = Command::new("pactl")
                .args(["list", "short", "sinks"])
                .stderr(Stdio::null())
                .output()
            else {
                return Vec::new();
            };
            if !out.status.success() {
                return Vec::new();
            }
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|line| {
                    let cols: Vec<&str> = line.split('\t').collect();
                    let name = cols.get(1)?.trim();
                    let pretty = name
                        .rsplit('.')
                        .next()
                        .unwrap_or(name)
                        .replace(['_', '-'], " ");
                    Some(AudioSink {
                        id: name.to_string(),
                        name: pretty,
                        active: name == default_name,
                    })
                })
                .take(4)
                .collect()
        }
        AudioBackend::Alsa | AudioBackend::None => Vec::new(),
    }
}

pub fn set_default_sink_with(backend: AudioBackend, sink_id: &str) {
    match backend {
        AudioBackend::WirePlumber => {
            let _ = run_ok("wpctl", &["set-default", sink_id]);
        }
        AudioBackend::PulseAudio => {
            let _ = run_ok("pactl", &["set-default-sink", sink_id]);
        }
        AudioBackend::Alsa | AudioBackend::None => {}
    }
}

#[must_use]
pub fn parse_wpctl_sinks(output: &str) -> Vec<AudioSink> {
    let mut in_audio = false;
    let mut in_sinks = false;
    let mut sinks = Vec::new();
    for line in output.lines() {
        if line.starts_with("Audio") {
            in_audio = true;
            continue;
        }
        if in_audio && !line.starts_with(' ') && !line.starts_with('├') && !line.starts_with('│') && !line.starts_with('└') && !line.is_empty() {
            break;
        }
        if !in_audio {
            continue;
        }
        if line.contains("Sinks:") {
            in_sinks = true;
            continue;
        }
        if in_sinks {
            if line.contains("Sources:") || line.contains("Filters:") || line.contains("Streams:") {
                break;
            }
            let cleaned = line.trim_start_matches(['│', '├', '└', '─', ' ']);
            if cleaned.is_empty() {
                continue;
            }
            let active = cleaned.starts_with('*');
            let body = cleaned.trim_start_matches(['*', ' ']);
            let Some((id_str, rest)) = body.split_once('.') else {
                continue;
            };
            if !id_str.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let name = rest.split('[').next().unwrap_or(rest).trim().to_string();
            sinks.push(AudioSink {
                id: id_str.to_string(),
                name,
                active,
            });
            if sinks.len() >= 4 {
                break;
            }
        }
    }
    sinks
}

pub fn adjust_volume(delta_percent: i8) {
    adjust_volume_with(AudioBackend::detect(), delta_percent);
}

pub fn toggle_mute() {
    toggle_mute_with(AudioBackend::detect());
}

fn command_exists(bin: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|d| d.join(bin).is_file())
}

fn run_ok(bin: &str, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[must_use]
pub fn parse_wpctl_volume(output: &str) -> Option<VolumeInfo> {
    let muted = output.contains("[MUTED]");
    let num = output
        .split_whitespace()
        .find_map(|tok| tok.parse::<f32>().ok())?;
    let percent = (num * 100.0).round().clamp(0.0, 150.0) as u8;
    Some(VolumeInfo { percent, muted })
}

#[must_use]
pub fn parse_first_percent(output: &str) -> Option<u8> {
    for tok in output.split(|c: char| !c.is_ascii_digit() && c != '%') {
        if let Some(num) = tok.strip_suffix('%') {
            if let Ok(v) = num.parse::<u16>() {
                return Some(v.min(150) as u8);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_and_meminfo() {
        let stat = "cpu  100 0 50 850 0 0 0 0 0 0\ncpu0 50 0 25 425 0 0 0 0 0 0\n";
        assert_eq!(parse_proc_stat(stat), Some((850, 1000)));

        let mem = "MemTotal:       16384000 kB\nMemFree:         2000000 kB\nMemAvailable:    8192000 kB\n";
        let (pct, _, _) = parse_meminfo(mem);
        assert!((pct - 50.0).abs() < 0.1);
    }

    #[test]
    fn parses_wpctl_and_pactl_volume_and_sinks() {
        assert_eq!(
            parse_wpctl_volume("Volume: 0.72 [MUTED]\n"),
            Some(VolumeInfo {
                percent: 72,
                muted: true
            })
        );
        assert_eq!(parse_first_percent("Volume: front-left: 42000 /  64% / -11.5 dB"), Some(64));

        let status = "Audio\n ├─ Sinks:\n │  *   42. Built-in Audio Analog Stereo [vol: 0.65]\n │      58. HDMI Output [vol: 1.00]\n ├─ Sources:\n";
        let sinks = parse_wpctl_sinks(status);
        assert_eq!(sinks.len(), 2);
        assert_eq!(sinks[0].id, "42");
        assert!(sinks[0].active);
        assert_eq!(sinks[1].name, "HDMI Output");
    }

    #[test]
    fn visually_eq_ignores_subpercent_jitter_and_net_rates() {
        let a = TelemetrySnapshot {
            cpu_percent: 12.2,
            mem_percent: 44.1,
            uptime_secs: 100,
            network: NetworkInfo {
                connected: true,
                kind: NetworkKind::Ethernet,
                interface: "eth0".into(),
                rx_kbps: 12.0,
                tx_kbps: 3.0,
                ..NetworkInfo::default()
            },
            ..TelemetrySnapshot::default()
        };
        let b = TelemetrySnapshot {
            cpu_percent: 12.4,
            mem_percent: 44.3,
            uptime_secs: 101,
            network: NetworkInfo {
                connected: true,
                kind: NetworkKind::Ethernet,
                interface: "eth0".into(),
                rx_kbps: 540.0,
                tx_kbps: 88.0,
                ..NetworkInfo::default()
            },
            ..TelemetrySnapshot::default()
        };
        assert!(a.visually_eq(&b));
    }
}
