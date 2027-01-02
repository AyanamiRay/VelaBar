//! Native Linux `/proc` & `/sys` hardware telemetry sampler for `KoraBar`:
//! - CPU usage %, Memory usage %, battery & Bluetooth peripheral batteries
//! - Backlight brightness %, on-demand Top 5 CPU/RAM processes
//! - Removable USB storage detection (for Pure KWin UDisks2 notifications)

use std::path::Path;

use kora_ipc::PowerState;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeripheralBattery {
    pub name: String,
    pub percent: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopProcess {
    pub pid: u32,
    pub name: String,
    pub rss_mib: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemTelemetry {
    pub cpu_percent: u8,
    pub mem_percent: u8,
    pub mem_used_mib: u32,
    pub mem_total_mib: u32,
    pub battery_percent: Option<u8>,
    pub power_state: Option<PowerState>,
    pub brightness_percent: Option<u8>,
    pub peripherals: Vec<PeripheralBattery>,
    pub removable_drives: Vec<String>,
}

/// Stateful sampler keeping previous `/proc/stat` jiffies for accurate delta CPU%.
#[derive(Debug, Default)]
pub struct TelemetrySampler {
    prev_total: u64,
    prev_idle: u64,
}

impl TelemetrySampler {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sample(&mut self) -> SystemTelemetry {
        let cpu_percent = self.read_cpu_percent();
        let (mem_percent, mem_used_mib, mem_total_mib) = read_mem_info();
        let (battery_percent, power_state, peripherals) = read_power_supplies();
        let brightness_percent = read_backlight_percent();
        let removable_drives = read_removable_drives();

        SystemTelemetry {
            cpu_percent,
            mem_percent,
            mem_used_mib,
            mem_total_mib,
            battery_percent,
            power_state,
            brightness_percent,
            peripherals,
            removable_drives,
        }
    }

    fn read_cpu_percent(&mut self) -> u8 {
        let Ok(raw) = std::fs::read_to_string("/proc/stat") else {
            return 0;
        };
        let Some(line) = raw.lines().next() else {
            return 0;
        };
        let nums: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .filter_map(|s| s.parse().ok())
            .collect();
        if nums.len() < 4 {
            return 0;
        }
        let idle = nums[3].saturating_add(nums.get(4).copied().unwrap_or(0));
        let total: u64 = nums.iter().copied().sum();
        let dt = total.saturating_sub(self.prev_total);
        let di = idle.saturating_sub(self.prev_idle);
        self.prev_total = total;
        self.prev_idle = idle;
        if dt == 0 {
            return 0;
        }
        let busy = dt.saturating_sub(di);
        ((busy.saturating_mul(100)) / dt).min(100) as u8
    }
}

fn read_mem_info() -> (u8, u32, u32) {
    let Ok(raw) = std::fs::read_to_string("/proc/meminfo") else {
        return (0, 0, 0);
    };
    let mut total_kb = 0u64;
    let mut avail_kb = 0u64;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        }
    }
    if total_kb == 0 {
        return (0, 0, 0);
    }
    let used_kb = total_kb.saturating_sub(avail_kb);
    let pct = ((used_kb * 100) / total_kb).min(100) as u8;
    (pct, (used_kb / 1024) as u32, (total_kb / 1024) as u32)
}

fn read_power_supplies() -> (Option<u8>, Option<PowerState>, Vec<PeripheralBattery>) {
    let mut main_bat: Option<u8> = None;
    let mut on_ac = false;
    let mut peripherals = Vec::new();

    let Ok(entries) = std::fs::read_dir("/sys/class/power_supply") else {
        return (None, Some(PowerState::Ac), peripherals);
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let ptype = std::fs::read_to_string(p.join("type"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if ptype.eq_ignore_ascii_case("Mains") {
            let online = std::fs::read_to_string(p.join("online"))
                .unwrap_or_default()
                .trim()
                .to_string();
            if online == "1" {
                on_ac = true;
            }
            continue;
        }
        if let Ok(cap_raw) = std::fs::read_to_string(p.join("capacity")) {
            if let Ok(cap) = cap_raw.trim().parse::<u8>() {
                if name.starts_with("BAT") {
                    main_bat = Some(cap.min(100));
                } else {
                    peripherals.push(PeripheralBattery {
                        name,
                        percent: cap.min(100),
                    });
                }
            }
        }
    }

    let state = match (main_bat, on_ac) {
        (Some(pct), false) if pct <= 20 => Some(PowerState::BatterySaver),
        (Some(_), false) => Some(PowerState::Battery),
        _ => Some(PowerState::Ac),
    };
    (main_bat, state, peripherals)
}

fn read_backlight_percent() -> Option<u8> {
    let entries = std::fs::read_dir("/sys/class/backlight").ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(cur_s) = std::fs::read_to_string(p.join("brightness")) else {
            continue;
        };
        let Ok(max_s) = std::fs::read_to_string(p.join("max_brightness")) else {
            continue;
        };
        let (Ok(cur), Ok(max)) = (cur_s.trim().parse::<u64>(), max_s.trim().parse::<u64>()) else {
            continue;
        };
        if let Some(pct) = cur.saturating_mul(100).checked_div(max) {
            return Some(pct.min(100) as u8);
        }
    }
    None
}

fn read_removable_drives() -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/block") else {
        return out;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let rem = std::fs::read_to_string(p.join("removable"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if rem == "1" {
            out.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    out.sort();
    out
}

/// On-demand Top-N memory consumers (only called when the user opens the SysMon popup!).
#[must_use]
pub fn sample_top_processes(limit: usize) -> Vec<TopProcess> {
    let mut procs = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return procs;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let p = entry.path();
        let Some(name) = read_trimmed(&p.join("comm")) else {
            continue;
        };
        let rss_mib = read_vm_rss_mib(&p.join("status")).unwrap_or(0);
        if rss_mib > 0 {
            procs.push(TopProcess { pid, name, rss_mib });
        }
    }
    procs.sort_by_key(|p| std::cmp::Reverse(p.rss_mib));
    procs.truncate(limit);
    procs
}

fn read_trimmed(path: &Path) -> Option<String> {
    Some(std::fs::read_to_string(path).ok()?.trim().to_string())
}

fn read_vm_rss_mib(path: &Path) -> Option<u32> {
    let raw = std::fs::read_to_string(path).ok()?;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some((kb / 1024) as u32);
        }
    }
    None
}
