//! Stop a daemon **and its entire process tree** cleanly.
//!
//! Directly modeled on `SmooAI/smooth`'s `daemon_stop.rs`:
//! - Collects the full descendant tree *before* sending any signal (so re-parenting
//!   cannot orphan children).
//! - Sends `SIGTERM`, waits up to `grace`, then `SIGKILL`s any survivors.
//! - Treats zombie processes (`Z`) as dead so `sp down` never hangs on unreaped children.

#[cfg(unix)]
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Default grace period after `SIGTERM` before escalating to `SIGKILL`.
pub const GRACE: Duration = Duration::from_secs(4);

/// Return `pid` and every descendant (parents before children).
#[must_use]
pub fn tree(pid: u32) -> Vec<u32> {
    let mut out = vec![pid];
    let mut i = 0;
    while i < out.len() {
        for c in direct_children(out[i]) {
            if !out.contains(&c) {
                out.push(c);
            }
        }
        i += 1;
    }
    out
}

/// True when `pid` is alive and NOT a zombie.
#[must_use]
pub fn alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let stat_path = format!("/proc/{pid}/stat");
        let Ok(content) = std::fs::read_to_string(stat_path) else {
            return false;
        };
        // Format: "pid (comm) state ..."
        if let Some(after_comm) = content.rfind(')') {
            let state = content[after_comm + 1..].trim_start().chars().next();
            return !matches!(state, Some('Z') | Some('X') | None);
        }
        true
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let Ok(out) = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        let s = String::from_utf8_lossy(&out.stdout);
        let t = s.trim_start();
        !t.is_empty() && !t.starts_with('Z')
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Send `SIGTERM` to `pid` and all descendants, wait up to `grace`, escalate to
/// `SIGKILL` for survivors, and return any PIDs still alive afterwards (empty = success).
#[must_use]
pub fn stop_tree(pid: u32, grace: Duration) -> Vec<u32> {
    let pids = tree(pid);
    for &p in &pids {
        send_signal("-TERM", p);
    }

    let deadline = Instant::now() + grace;
    while Instant::now() < deadline && pids.iter().any(|&p| alive(p)) {
        std::thread::sleep(Duration::from_millis(80));
    }

    for &p in pids.iter().filter(|&&p| alive(p)) {
        send_signal("-KILL", p);
    }

    let kill_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < kill_deadline && pids.iter().any(|&p| alive(p)) {
        std::thread::sleep(Duration::from_millis(50));
    }

    pids.into_iter().filter(|&p| alive(p)).collect()
}

fn direct_children(pid: u32) -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        // Fast native Linux path via /proc/<pid>/task/*/children
        let mut kids = Vec::new();
        let task_dir = format!("/proc/{pid}/task");
        if let Ok(entries) = std::fs::read_dir(task_dir) {
            for entry in entries.flatten() {
                let children_file = entry.path().join("children");
                if let Ok(text) = std::fs::read_to_string(children_file) {
                    for tok in text.split_whitespace() {
                        if let Ok(c) = tok.parse::<u32>() {
                            if !kids.contains(&c) {
                                kids.push(c);
                            }
                        }
                    }
                }
            }
        }
        if !kids.is_empty() {
            return kids;
        }
    }

    #[cfg(unix)]
    {
        let Ok(out) = Command::new("pgrep")
            .args(["-P", &pid.to_string()])
            .stderr(Stdio::null())
            .output()
        else {
            return Vec::new();
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    }

    #[cfg(not(unix))]
    {
        let _ = pid;
        Vec::new()
    }
}

fn send_signal(sig: &str, pid: u32) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args([sig, &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    {
        let _ = (sig, pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dead_pid_tree_stops_cleanly() {
        assert!(stop_tree(u32::MAX - 17, Duration::from_millis(10)).is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn stop_tree_terminates_parent_and_child() {
        let mut sh = Command::new("sh")
            .args(["-c", "sleep 60; sleep 60"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = sh.id();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && tree(pid).len() < 2 {
            std::thread::sleep(Duration::from_millis(30));
        }
        let pids = tree(pid);
        assert!(pids.len() >= 2, "expected parent + child: {pids:?}");
        let child = pids[1];

        let survivors = stop_tree(pid, Duration::from_secs(2));
        assert!(survivors.is_empty(), "survivors: {survivors:?}");
        assert!(!alive(child));
        let _ = sh.wait();
    }
}
