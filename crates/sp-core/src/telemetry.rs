//! Lightweight, non-crashing Linux system telemetry for taskbar applets.
//!
//! Reads directly from `/proc` and `/sys` plus cached single-probe audio backend
//! detection (`wpctl` / `pactl` / `amixer`). Includes `TelemetryWorker` so the
//! UI main thread NEVER blocks on external audio command forks.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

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
}

impl TelemetrySnapshot {
    /// True when everything rendered on the taskbar bar is visually identical
    /// (avoids wasted full-bar repaints & X11 blits when nothing changed).
    #[must_use]
    pub fn visually_eq(&self, other: &Self) -> bool {
        (self.cpu_percent.round() as i32 == other.cpu_percent.round() as i32)
            && (self.mem_percent.round() as i32 == other.mem_percent.round() as i32)
            && self.battery == other.battery
            && self.network == other.network
            && self.volume == other.volume
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatteryInfo {
    pub percent: u8,
    pub charging: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkInfo {
    pub connected: bool,
    pub kind: NetworkKind,
    pub interface: String,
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

/// Stateful sampler that tracks previous `/proc/stat` ticks and caches the audio backend.
#[derive(Debug)]
pub struct TelemetrySampler {
    prev_cpu: Option<(u64, u64)>,
    audio_backend: AudioBackend,
    last_volume: Option<VolumeInfo>,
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
            audio_backend: AudioBackend::detect(),
            last_volume: None,
        }
    }

    #[must_use]
    pub fn audio_backend(&self) -> AudioBackend {
        self.audio_backend
    }

    pub fn sample(&mut self, include_volume: bool) -> TelemetrySnapshot {
        let cpu_percent = self.sample_cpu();
        let (mem_percent, mem_used_gib, mem_total_gib) = sample_memory();
        let battery = sample_battery();
        let network = sample_network();
        let volume = if include_volume {
            self.last_volume = sample_volume_with(self.audio_backend);
            self.last_volume
        } else {
            None
        };
        let uptime_secs = sample_uptime();

        TelemetrySnapshot {
            cpu_percent,
            mem_percent,
            mem_used_gib,
            mem_total_gib,
            battery,
            network,
            volume,
            uptime_secs,
        }
    }

    /// Sample `/proc` and `/sys` without running external audio commands (keeps cached volume).
    pub fn sample_fast(&mut self, include_volume: bool) -> TelemetrySnapshot {
        let cpu_percent = self.sample_cpu();
        let (mem_percent, mem_used_gib, mem_total_gib) = sample_memory();
        let battery = sample_battery();
        let network = sample_network();
        let uptime_secs = sample_uptime();
        TelemetrySnapshot {
            cpu_percent,
            mem_percent,
            mem_used_gib,
            mem_total_gib,
            battery,
            network,
            volume: if include_volume {
                self.last_volume
            } else {
                None
            },
            uptime_secs,
        }
    }

    fn sample_cpu(&mut self) -> f32 {
        let Ok(raw) = std::fs::read_to_string("/proc/stat") else {
            return 0.0;
        };
        let Some((idle, total)) = parse_proc_stat(&raw) else {
            return 0.0;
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
        pct
    }
}

enum WorkerCmd {
    AdjustVolume(i8),
    ToggleMute,
    SetIncludeVolume(bool),
    Stop,
}

/// Asynchronous background telemetry worker — keeps the X11 UI thread 100% non-blocking!
pub struct TelemetryWorker {
    latest: Arc<Mutex<TelemetrySnapshot>>,
    generation: Arc<AtomicU64>,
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
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<WorkerCmd>();

        let latest_bg = Arc::clone(&latest);
        let gen_bg = Arc::clone(&generation);
        let stop_bg = Arc::clone(&stop);

        let _ = std::thread::Builder::new()
            .name("sp-telemetry".into())
            .spawn(move || {
                let mut inc_vol = include_volume;
                let mut last_vol_poll = Instant::now();
                let mut last_sys_poll = Instant::now();

                while !stop_bg.load(Ordering::Relaxed) {
                    let wait = Duration::from_millis(500);
                    match rx.recv_timeout(wait) {
                        Ok(WorkerCmd::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Ok(WorkerCmd::SetIncludeVolume(v)) => {
                            inc_vol = v;
                            let snap = sampler.sample(inc_vol);
                            publish(&latest_bg, &gen_bg, snap);
                            last_vol_poll = Instant::now();
                            last_sys_poll = Instant::now();
                            continue;
                        }
                        Ok(WorkerCmd::AdjustVolume(delta)) => {
                            adjust_volume_with(sampler.audio_backend(), delta);
                            let snap = sampler.sample(inc_vol);
                            publish(&latest_bg, &gen_bg, snap);
                            last_vol_poll = Instant::now();
                            continue;
                        }
                        Ok(WorkerCmd::ToggleMute) => {
                            toggle_mute_with(sampler.audio_backend());
                            let snap = sampler.sample(inc_vol);
                            publish(&latest_bg, &gen_bg, snap);
                            last_vol_poll = Instant::now();
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }

                    if last_sys_poll.elapsed() >= Duration::from_secs(2) {
                        last_sys_poll = Instant::now();
                        let poll_vol = inc_vol && last_vol_poll.elapsed() >= Duration::from_secs(4);
                        let snap = if poll_vol {
                            last_vol_poll = Instant::now();
                            sampler.sample(inc_vol)
                        } else {
                            sampler.sample_fast(inc_vol)
                        };
                        publish(&latest_bg, &gen_bg, snap);
                    }
                }
            });

        Self {
            latest,
            generation,
            stop,
            tx,
        }
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn snapshot(&self) -> TelemetrySnapshot {
        self.latest
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn set_include_volume(&self, include: bool) {
        let _ = self.tx.send(WorkerCmd::SetIncludeVolume(include));
    }

    pub fn adjust_volume(&self, delta_percent: i8) {
        let _ = self.tx.send(WorkerCmd::AdjustVolume(delta_percent));
    }

    pub fn toggle_mute(&self) {
        let _ = self.tx.send(WorkerCmd::ToggleMute);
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

fn publish(latest: &Mutex<TelemetrySnapshot>, generation: &AtomicU64, snap: TelemetrySnapshot) {
    if let Ok(mut guard) = latest.lock() {
        let changed = !guard.visually_eq(&snap) || guard.uptime_secs / 60 != snap.uptime_secs / 60;
        *guard = snap;
        if changed {
            generation.fetch_add(1, Ordering::Release);
        }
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
            };
        }
        ethernet = Some(name);
    }
    if let Some(iface) = ethernet {
        return NetworkInfo {
            connected: true,
            kind: NetworkKind::Ethernet,
            interface: iface,
        };
    }
    NetworkInfo::default()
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
            let _ = run_ok("wpctl", &["set-volume", "-l", "1.0", "@DEFAULT_AUDIO_SINK@", &wp_arg]);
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
    fn parses_wpctl_and_pactl_volume() {
        assert_eq!(
            parse_wpctl_volume("Volume: 0.72 [MUTED]\n"),
            Some(VolumeInfo {
                percent: 72,
                muted: true
            })
        );
        assert_eq!(parse_first_percent("Volume: front-left: 42000 /  64% / -11.5 dB"), Some(64));
    }

    #[test]
    fn visually_eq_ignores_subpercent_jitter() {
        let a = TelemetrySnapshot {
            cpu_percent: 12.2,
            mem_percent: 44.1,
            uptime_secs: 100,
            ..TelemetrySnapshot::default()
        };
        let b = TelemetrySnapshot {
            cpu_percent: 12.4,
            mem_percent: 44.3,
            uptime_secs: 101,
            ..TelemetrySnapshot::default()
        };
        assert!(a.visually_eq(&b));
    }
}
