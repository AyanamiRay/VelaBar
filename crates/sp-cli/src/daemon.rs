//! `sp up`, `sp down`, `sp restart`, `sp status`, and the crash/hang auto-recovery supervisor.
//!
//! Combines `SmooAI/smooth`'s four reliability pillars:
//! 1. Kernel `flock` single-instance enforcement (`single_instance.rs`)
//! 2. Pure supervision state machine with backoff & hung detection (`supervisor.rs`)
//! 3. Full process-tree termination (`proc_tree.rs`)
//! 4. Unified health probe with actionable two-line diagnostics (`health.rs`)

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anstream::println;
use anyhow::{bail, Context, Result};
use owo_colors::OwoColorize;
use sp_core::gnome;
use sp_core::health::{self, Health};
use sp_core::ipc::{self, IpcRequest};
use sp_core::logfile::RotatingLog;
use sp_core::paths::AppPaths;
use sp_core::proc_tree;
use sp_core::service;
use sp_core::settings::Resolver;
use sp_core::single_instance::{self, LockOutcome};
use sp_core::supervisor::{
    self, DaemonPhase, SupervisorAction, SupervisorEvent, SupervisorPolicy, SupervisorState,
};
use sp_panel::runtime::{self, RunOptions};
use sp_panel::x11_env;

use crate::boot_ui::{self, BootIndicator};

/// Options for `sp up`.
#[derive(Debug, Clone)]
pub struct UpOpts {
    pub foreground: bool,
    pub wait_display: bool,
    pub no_supervisor: bool,
    pub dump_png: Option<PathBuf>,
    pub exit_after_ms: Option<u64>,
}

/// Entrypoint for `sp up`.
pub fn cmd_up(opts: UpOpts) -> Result<()> {
    let paths = AppPaths::discover()?;
    paths.ensure_dirs()?;
    let config = Resolver::from_process()?.to_panel_config();
    let wait_dur = if opts.wait_display {
        Duration::from_secs(u64::from(config.wait_display_secs))
    } else {
        Duration::from_secs(3)
    };

    // Direct foreground panel mode (used by `--no-supervisor` or headless verification)
    if opts.foreground && opts.no_supervisor {
        return runtime::run_panel(
            &paths,
            RunOptions {
                wait_display: wait_dur,
                dump_png: opts.dump_png,
                exit_after_ms: opts.exit_after_ms,
            },
        );
    }

    // Foreground supervised mode (what `systemd --user` and detached `sp up` invoke)
    if opts.foreground {
        return run_supervisor(&paths, wait_dur);
    }

    // Background interactive launch (Smooth's animated boot cascade!)
    if let Health::Up { status } = health::probe(&paths.socket_path()) {
        println!(
            "\n  {} smooth-panel is already running {} ({}, {}, {})\n",
            "✓".green().bold(),
            format!("pid {}", status.pid).dimmed(),
            status.geometry.cyan(),
            status.position,
            status.theme
        );
        return Ok(());
    }

    let ind = BootIndicator::new("booting");

    let s_lock = ind.step("checking single-instance lock");
    if let Some(pid) = single_instance::is_locked(&paths.supervisor_lock_file()) {
        if health::probe(&paths.socket_path()).is_up() {
            s_lock.ok_detail(Some(&format!("already active pid {pid}")));
            ind.finish();
            return Ok(());
        }
    }
    s_lock.ok();

    let s_disp = ind.step("checking X11 display");
    if !opts.wait_display && !x11_env::is_display_reachable() {
        s_disp.fail("no X11 display reachable");
        ind.finish();
        println!(
            "\n  {} Ensure you are in an X11 session (`echo $DISPLAY`) or pass `--wait-display`.\n  {} Run {} for full diagnostics.\n",
            "→".dimmed(),
            "→".dimmed(),
            "sp doctor".cyan()
        );
        bail!("X11 display unreachable");
    }
    s_disp.ok_detail(std::env::var("DISPLAY").ok().as_deref());

    let s_spawn = ind.step("launching supervised taskbar");
    let exe = std::env::current_exe().context("resolving smooth-panel executable")?;
    let sup_log = RotatingLog::new(paths.supervisor_log());
    let log_out = sup_log.open_for_redirect()?;
    let log_err = log_out.try_clone()?;

    let mut cmd = Command::new(&exe);
    cmd.args(["up", "--foreground"]);
    if opts.wait_display {
        cmd.arg("--wait-display");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err));

    let child = cmd.spawn().context("spawning smooth-panel supervisor")?;
    let sup_pid = child.id();
    let _ = std::fs::write(paths.pid_file(), format!("{sup_pid}\n"));
    s_spawn.ok_detail(Some(&format!("supervisor pid {sup_pid}")));

    let s_health = ind.step("health check");
    let deadline = Instant::now() + Duration::from_secs(if opts.wait_display { 15 } else { 8 });
    loop {
        if let Health::Up { status } = health::probe_with_timeout(
            &paths.socket_path(),
            Duration::from_millis(400),
        ) {
            s_health.ok_detail(Some(&format!(
                "{} {} · {} · {} windows",
                status.geometry, status.position, status.theme, status.window_count
            )));
            ind.finish();
            println!();
            return Ok(());
        }
        if Instant::now() >= deadline {
            s_health.fail("timed out waiting for panel IPC socket");
            ind.finish();
            println!(
                "\n  {} Check logs with: {}\n",
                "→".dimmed(),
                "sp service logs".cyan()
            );
            bail!("panel did not answer health probe in time");
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

/// Internal panel worker subcommand executed by the supervisor.
pub fn cmd_panel_run(wait_display: bool, dump_png: Option<PathBuf>, exit_after_ms: Option<u64>) -> Result<()> {
    let paths = AppPaths::discover()?;
    let config = Resolver::from_process()?.to_panel_config();
    let wait_dur = if wait_display {
        Duration::from_secs(u64::from(config.wait_display_secs))
    } else {
        Duration::from_secs(3)
    };
    runtime::run_panel(
        &paths,
        RunOptions {
            wait_display: wait_dur,
            dump_png,
            exit_after_ms,
        },
    )
}

/// Long-running crash & hang supervision loop (modeled on `SmooAI/smooth`'s `supervisor.ts`).
fn run_supervisor(paths: &AppPaths, wait_display: Duration) -> Result<()> {
    let _lock = match single_instance::try_acquire(&paths.supervisor_lock_file())? {
        LockOutcome::Acquired(l) => l,
        LockOutcome::AlreadyRunning { existing_pid } => {
            tracing::info!(?existing_pid, "supervisor already running; exiting cleanly");
            return Ok(());
        }
    };

    let _ = std::fs::write(paths.pid_file(), format!("{}\n", std::process::id()));
    let sup_log = RotatingLog::new(paths.supervisor_log());
    let panel_log = RotatingLog::new(paths.panel_log());
    let _ = sup_log.append_line("supervisor", &format!("started pid {}", std::process::id()));

    // Wait for X11 display readiness before spawning the panel child
    if wait_display > Duration::ZERO {
        if let Err(e) = x11_env::connect_with_wait(wait_display) {
            let _ = sup_log.append_line("supervisor", &format!("display unavailable: {e}"));
            return Err(e);
        }
    }

    let config = Resolver::from_process()?.to_panel_config();
    let policy = SupervisorPolicy {
        max_attempts: u32::from(config.supervisor_max_attempts),
        ..SupervisorPolicy::default()
    };
    let health_interval = Duration::from_secs(u64::from(config.supervisor_health_interval_secs));

    let stop_flag = Arc::new(AtomicBool::new(false));
    {
        let f = Arc::clone(&stop_flag);
        let _ = ctrlc::set_handler(move || {
            f.store(true, Ordering::SeqCst);
        });
    }

    let exe = std::env::current_exe().context("resolving smooth-panel executable")?;
    let mut state = SupervisorState::default();
    let mut child: Option<Child> = None;
    let mut last_probe = Instant::now();
    let mut next_spawn_at: Option<Instant> = Some(Instant::now());

    loop {
        if stop_flag.load(Ordering::SeqCst) {
            let tr = supervisor::reduce(state, SupervisorEvent::Stopping, policy);
            log_actions(&sup_log, &tr.actions);
            terminate_child(paths, child.take());
            let _ = std::fs::remove_file(paths.pid_file());
            return Ok(());
        }

        // Spawn child when scheduled
        if child.is_none() {
            if let Some(when) = next_spawn_at {
                if Instant::now() >= when {
                    next_spawn_at = None;
                    match spawn_panel_child(&exe, &panel_log) {
                        Ok(c) => {
                            let pid = c.id();
                            let tr = supervisor::reduce(
                                state,
                                SupervisorEvent::Spawned {
                                    pid,
                                    at_ms: now_ms(),
                                },
                                policy,
                            );
                            log_actions(&sup_log, &tr.actions);
                            state = tr.state;
                            child = Some(c);
                            last_probe = Instant::now();
                        }
                        Err(e) => {
                            let _ = sup_log.append_line("supervisor", &format!("spawn failed: {e}"));
                            let tr = supervisor::reduce(
                                state,
                                SupervisorEvent::Exited {
                                    code: Some(1),
                                    signal: None,
                                    at_ms: now_ms(),
                                    display_alive: x11_env::is_display_reachable(),
                                },
                                policy,
                            );
                            log_actions(&sup_log, &tr.actions);
                            state = tr.state;
                            if handle_terminal_actions(&tr.actions, &mut next_spawn_at) {
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }

        // Reap child if it exited
        if let Some(c) = child.as_mut() {
            match c.try_wait() {
                Ok(Some(status)) => {
                    child = None;
                    let code = status.code();
                    let signal = signal_string(&status);
                    // Brief pause before checking display reachability so Xorg logout settles
                    if code != Some(0) {
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    let display_alive = x11_env::is_display_reachable();
                    let tr = supervisor::reduce(
                        state,
                        SupervisorEvent::Exited {
                            code,
                            signal,
                            at_ms: now_ms(),
                            display_alive,
                        },
                        policy,
                    );
                    log_actions(&sup_log, &tr.actions);
                    state = tr.state;
                    if handle_terminal_actions(&tr.actions, &mut next_spawn_at) {
                        let _ = std::fs::remove_file(paths.pid_file());
                        return Ok(());
                    }
                }
                Ok(None) => {
                    // Periodic IPC health probe (startup check or hung UI check)
                    let probe_due = match state.phase {
                        DaemonPhase::Starting => last_probe.elapsed() >= Duration::from_millis(500),
                        DaemonPhase::Running => last_probe.elapsed() >= health_interval,
                        _ => false,
                    };
                    if probe_due {
                        last_probe = Instant::now();
                        let alive = health::ping(&paths.socket_path(), Duration::from_secs(3));
                        let ev = if alive {
                            Some(SupervisorEvent::Healthy { at_ms: now_ms() })
                        } else if state.phase == DaemonPhase::Starting {
                            let elapsed = state
                                .started_at_ms
                                .map_or(0, |s| now_ms().saturating_sub(s));
                            (elapsed > 15_000).then(|| SupervisorEvent::StartTimeout { at_ms: now_ms() })
                        } else {
                            Some(SupervisorEvent::Unhealthy { at_ms: now_ms() })
                        };

                        if let Some(ev) = ev {
                            let tr = supervisor::reduce(state, ev, policy);
                            log_actions(&sup_log, &tr.actions);
                            state = tr.state;
                            if tr.actions.contains(&SupervisorAction::Kill) {
                                terminate_child(paths, child.take());
                            }
                        }
                    }
                }
                Err(e) => {
                    let _ = sup_log.append_line("supervisor", &format!("wait error: {e}"));
                }
            }
        }

        std::thread::sleep(Duration::from_millis(120));
    }
}

fn spawn_panel_child(exe: &std::path::Path, panel_log: &RotatingLog) -> Result<Child> {
    let out = panel_log.open_for_redirect()?;
    let err = out.try_clone()?;
    Command::new(exe)
        .args(["panel-run", "--wait-display"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .spawn()
        .context("spawning panel-run child")
}

fn terminate_child(paths: &AppPaths, child: Option<Child>) {
    // 1. Ask panel to shut down cleanly via IPC so XEmbed tray icons unparent gracefully
    let _ = ipc::send_request(
        &paths.socket_path(),
        &IpcRequest::Shutdown,
        Duration::from_millis(600),
    );
    if let Some(mut c) = child {
        let pid = c.id();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if c.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = proc_tree::stop_tree(pid, proc_tree::GRACE);
        let _ = c.wait();
    }
}

fn handle_terminal_actions(
    actions: &[SupervisorAction],
    next_spawn_at: &mut Option<Instant>,
) -> bool {
    for a in actions {
        match a {
            SupervisorAction::Respawn { delay_ms } => {
                *next_spawn_at = Some(Instant::now() + Duration::from_millis(*delay_ms));
            }
            SupervisorAction::ExitClean | SupervisorAction::GiveUp => return true,
            SupervisorAction::Kill | SupervisorAction::Log(_) => {}
        }
    }
    false
}

fn log_actions(log: &RotatingLog, actions: &[SupervisorAction]) {
    for a in actions {
        if let SupervisorAction::Log(msg) = a {
            let _ = log.append_line("supervisor", msg);
        }
    }
}

/// Entrypoint for `sp down` — stops both supervisor and panel process trees cleanly.
pub fn cmd_down() -> Result<()> {
    let paths = AppPaths::discover()?;

    let mut targets = Vec::new();
    if let Some(pid) = single_instance::is_locked(&paths.supervisor_lock_file()) {
        if pid > 0 {
            targets.push(pid);
        }
    }
    if let Some(pid) = single_instance::is_locked(&paths.panel_lock_file()) {
        if pid > 0 && !targets.contains(&pid) {
            targets.push(pid);
        }
    }
    if let Ok(raw) = std::fs::read_to_string(paths.pid_file()) {
        if let Ok(pid) = raw.trim().parse::<u32>() {
            if proc_tree::alive(pid) && !targets.contains(&pid) {
                targets.push(pid);
            }
        }
    }

    // Try graceful IPC shutdown first so tray icons unparent cleanly
    let ipc_ok = ipc::send_request(
        &paths.socket_path(),
        &IpcRequest::Shutdown,
        Duration::from_millis(800),
    )
    .is_ok();

    if targets.is_empty() && !ipc_ok {
        println!("\n  {} smooth-panel is not running.\n", "ℹ".cyan());
        return Ok(());
    }

    // Give graceful shutdown a moment before signalling process trees
    if ipc_ok {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && targets.iter().any(|&p| proc_tree::alive(p)) {
            std::thread::sleep(Duration::from_millis(60));
        }
    }

    let mut survivors = Vec::new();
    for pid in targets {
        if proc_tree::alive(pid) {
            survivors.extend(proc_tree::stop_tree(pid, proc_tree::GRACE));
        }
    }

    let _ = std::fs::remove_file(paths.pid_file());
    if !health::probe(&paths.socket_path()).is_up() {
        let _ = std::fs::remove_file(paths.socket_path());
    }

    if !survivors.is_empty() {
        bail!("could not stop process(es): {survivors:?}");
    }

    println!("\n  {} smooth-panel stopped cleanly.\n", "✓".green().bold());
    Ok(())
}

/// Entrypoint for `sp restart`.
pub fn cmd_restart() -> Result<()> {
    cmd_down()?;
    cmd_up(UpOpts {
        foreground: false,
        wait_display: false,
        no_supervisor: false,
        dump_png: None,
        exit_after_ms: None,
    })
}

/// Entrypoint for `sp status`.
pub fn cmd_status(json: bool) -> Result<()> {
    let paths = AppPaths::discover()?;
    let h = health::probe(&paths.socket_path());
    let svc = service::inspect(&paths);
    let gp = gnome::inspect(&paths);
    let sup_pid = single_instance::is_locked(&paths.supervisor_lock_file());

    if json {
        let payload = match &h {
            Health::Up { status } => serde_json::json!({
                "healthy": true,
                "supervisor_pid": sup_pid,
                "panel": status,
                "autostart": svc,
                "gnome_panel": gp,
            }),
            Health::Down { reason } => serde_json::json!({
                "healthy": false,
                "state": "down",
                "reason": reason,
                "supervisor_pid": sup_pid,
                "autostart": svc,
                "gnome_panel": gp,
            }),
            Health::Foreign { detail } => serde_json::json!({
                "healthy": false,
                "state": "foreign",
                "detail": detail,
                "autostart": svc,
                "gnome_panel": gp,
            }),
        };
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    println!();
    match h {
        Health::Up { status } => {
            println!(
                "  {} {} {}",
                "✓".green().bold(),
                boot_ui::wordmark(),
                format!("v{} · running", status.version).green()
            );
            println!(
                "    {}  pid {} {} · uptime {}",
                "Process:  ".dimmed(),
                status.pid.to_string().cyan(),
                sup_pid
                    .map(|p| format!("(supervisor pid {p})"))
                    .unwrap_or_else(|| "(unsupervised)".to_string())
                    .dimmed(),
                format_uptime(status.uptime_secs)
            );
            println!(
                "    {}  {} · monitor {} · {} ({})",
                "Display:  ".dimmed(),
                status.display.cyan(),
                status.monitor,
                status.geometry,
                status.position
            );
            println!(
                "    {}  {} · {} windows · workspace {}/{} · {} tray icons",
                "Desktop:  ".dimmed(),
                status.theme.cyan(),
                status.window_count,
                status.active_workspace + 1,
                status.workspace_count,
                status.tray_icon_count
            );
            println!(
                "    {}  CPU {:.0}% · RAM {:.0}%",
                "System:   ".dimmed(),
                status.cpu_percent,
                status.mem_percent
            );
        }
        other => {
            if let Some([what, fix]) = other.failure_lines(&paths.socket_path()) {
                println!("  {} {} {}", "✗".red().bold(), boot_ui::wordmark(), what.red());
                println!("    {} {}", "→".dimmed(), fix.cyan());
            }
        }
    }

    let autostart_label = if svc.xdg_autostart_installed && svc.systemd_enabled {
        "enabled (XDG Panel-phase + systemd graphical-session)".green().to_string()
    } else if svc.xdg_autostart_installed {
        "enabled (XDG Panel-phase autostart)".green().to_string()
    } else if svc.systemd_enabled {
        "enabled (systemd graphical-session)".green().to_string()
    } else {
        "not installed — run `sp service install`".yellow().to_string()
    };
    println!("    {}  {autostart_label}", "Autostart:".dimmed());

    let gp_label = if !gp.installed {
        "not installed".dimmed().to_string()
    } else if gp.is_replaced() {
        "replaced cleanly (backup saved)".green().to_string()
    } else if !gp.running_pids.is_empty() {
        format!("RUNNING (pids {:?}) — run `sp gnome replace`", gp.running_pids)
            .yellow()
            .to_string()
    } else {
        "installed (not disabled) — run `sp gnome replace`".dimmed().to_string()
    };
    println!("    {}  {gp_label}", "GNOME Bar:".dimmed());
    println!();
    Ok(())
}

fn format_uptime(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn signal_string(status: &std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    status.signal().map(|s| format!("SIG({s})"))
}

#[cfg(not(unix))]
fn signal_string(_status: &std::process::ExitStatus) -> Option<String> {
    None
}
