//! Lightweight, non-crashing Linux system telemetry for taskbar applets.
//!
//! Reads directly from `/proc` and `/sys` (zero D-Bus crashes, zero heavy daemons)
//! plus optional non-blocking audio control via `wpctl` (PipeWire) / `pactl` (PulseAudio)
//! / `amixer` (ALSA).

use std::path::Path;
use std::process::{Command, Stdio};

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

/// Stateful sampler that tracks previous `/proc/stat` ticks for accurate CPU %.
#[derive(Debug, Default)]
pub struct TelemetrySampler {
    prev_cpu: Option<(u64, u64)>,
}

impl TelemetrySampler {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sample(&mut self, include_volume: bool) -> TelemetrySnapshot {
        let cpu_percent = self.sample_cpu();
        let (mem_percent, mem_used_gib, mem_total_gib) = sample_memory();
        let battery = sample_battery();
        let network = sample_network();
        let volume = if include_volume { sample_volume() } else { None };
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

/// Probe current audio sink volume using PipeWire (`wpctl`), PulseAudio (`pactl`), or ALSA (`amixer`).
#[must_use]
pub fn sample_volume() -> Option<VolumeInfo> {
    // 1. PipeWire (Debian 12+ default)
    if let Ok(out) = Command::new("wpctl")
        .args(["get-volume", "@DEFAULT_AUDIO_SINK@"])
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(info) = parse_wpctl_volume(&text) {
                return Some(info);
            }
        }
    }
    // 2. PulseAudio
    if let Ok(out) = Command::new("pactl")
        .args(["get-sink-volume", "@DEFAULT_SINK@"])
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(pct) = parse_first_percent(&text) {
                let muted = Command::new("pactl")
                    .args(["get-sink-mute", "@DEFAULT_SINK@"])
                    .stderr(Stdio::null())
                    .output()
                    .ok()
                    .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains("yes"));
                return Some(VolumeInfo { percent: pct, muted });
            }
        }
    }
    // 3. ALSA fallback
    if let Ok(out) = Command::new("amixer")
        .args(["get", "Master"])
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(pct) = parse_first_percent(&text) {
                let muted = text.contains("[off]");
                return Some(VolumeInfo { percent: pct, muted });
            }
        }
    }
    None
}

/// Adjust system volume by `delta_percent` (e.g. `+5` or `-5`).
pub fn adjust_volume(delta_percent: i8) {
    let abs = delta_percent.unsigned_abs();
    let wp_arg = if delta_percent >= 0 {
        format!("{abs}%+")
    } else {
        format!("{abs}%-")
    };
    if run_ok("wpctl", &["set-volume", "-l", "1.0", "@DEFAULT_AUDIO_SINK@", &wp_arg]) {
        return;
    }
    let pa_arg = if delta_percent >= 0 {
        format!("+{abs}%")
    } else {
        format!("-{abs}%")
    };
    if run_ok("pactl", &["set-sink-volume", "@DEFAULT_SINK@", &pa_arg]) {
        return;
    }
    let _ = run_ok("amixer", &["sset", "Master", &wp_arg]);
}

/// Toggle system audio mute.
pub fn toggle_mute() {
    if run_ok("wpctl", &["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"]) {
        return;
    }
    if run_ok("pactl", &["set-sink-mute", "@DEFAULT_SINK@", "toggle"]) {
        return;
    }
    let _ = run_ok("amixer", &["sset", "Master", "toggle"]);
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
    // Example: "Volume: 0.65" or "Volume: 0.65 [MUTED]"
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
}
