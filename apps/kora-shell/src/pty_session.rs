//! Real Linux PTY terminal session backed by `kora_sys::LinuxPty` + `kora_vt::TerminalState`
//! with a dedicated reader thread and `KoraBar`/`KoraNotify` IPC event propagation.

use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};
use kora_ipc::{AlertKind, BusMessage, KoraBusClient, ProgressState};
use kora_vt::{TerminalState, VtEvent};

/// Live local shell PTY paired with a thread-safe `kora-vt` state machine.
pub struct PtyTerminalSession {
    #[cfg(target_os = "linux")]
    pty: kora_sys::LinuxPty,
    #[cfg(target_os = "linux")]
    writer: std::fs::File,
    #[cfg(unix)]
    wake_rx: Option<UnixStream>,
    pub vt: Arc<Mutex<TerminalState>>,
    pub dirty: Arc<AtomicBool>,
    pub exited: Arc<AtomicBool>,
    pub pane_id: String,
    pub prod_danger: bool,
    pub read_only: bool,
}

impl PtyTerminalSession {
    #[cfg(target_os = "linux")]
    pub fn spawn_local_shell(
        pane_id: impl Into<String>,
        cols: u16,
        rows: u16,
        cwd: Option<&Path>,
        program_override: Option<(&str, &[String])>,
    ) -> Result<Self> {
        let pane_id = pane_id.into();
        let pty = kora_sys::LinuxPty::open(cols, rows).context("opening Linux PTY")?;
        let shell_bin = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into());
        let (prog, args): (&str, Vec<String>) = match program_override {
            Some((p, a)) => (p, a.to_vec()),
            None => (&shell_bin, Vec::new()),
        };

        // Inject non-intrusive local OSC 7 / OSC 133 shell integration env for local bash/zsh
        let extra_env: Vec<(&str, &str)> = vec![
            ("KORA_SHELL", "1"),
            ("KORA_PANE_ID", &pane_id),
        ];
        let mut child = pty
            .spawn_child(prog, &args, cwd, &extra_env)
            .with_context(|| format!("spawning PTY child '{prog}'"))?;

        let mut reader = pty.try_clone_master()?;
        let writer = pty.try_clone_master()?;
        let vt = Arc::new(Mutex::new(TerminalState::new(
            usize::from(cols),
            usize::from(rows),
            5000,
        )));
        let dirty = Arc::new(AtomicBool::new(true));
        let exited = Arc::new(AtomicBool::new(false));

        let vt_bg = Arc::clone(&vt);
        let dirty_bg = Arc::clone(&dirty);
        let exited_bg = Arc::clone(&exited);
        let pid_bg = pane_id.clone();

        let (wake_rx, mut wake_tx) = match UnixStream::pair() {
            Ok((rx, tx)) => {
                let _ = rx.set_nonblocking(true);
                let _ = tx.set_nonblocking(true);
                (Some(rx), Some(tx))
            }
            Err(_) => (None, None),
        };

        thread::Builder::new()
            .name(format!("kora-pty-{pane_id}"))
            .spawn(move || {
                let bus = KoraBusClient::default_for("kora-shell");
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => {
                            let _ = child.wait();
                            exited_bg.store(true, Ordering::SeqCst);
                            if let Some(tx) = &mut wake_tx {
                                let _ = tx.write_all(&[1]);
                            }
                            break;
                        }
                        Ok(n) => {
                            let events = {
                                let mut guard = vt_bg.lock().unwrap_or_else(|e| e.into_inner());
                                guard.feed_bytes(&buf[..n]);
                                guard.drain_events()
                            };
                            dirty_bg.store(true, Ordering::SeqCst);
                            if let Some(tx) = &mut wake_tx {
                                let _ = tx.write_all(&[1]);
                            }
                            for ev in events {
                                dispatch_vt_event_to_bus(&bus, &pid_bg, ev);
                            }
                        }
                    }
                }
            })?;

        Ok(Self {
            pty,
            writer,
            wake_rx,
            vt,
            dirty,
            exited,
            pane_id,
            prod_danger: false,
            read_only: false,
        })
    }

    #[cfg(unix)]
    pub fn try_clone_wakeup_fd(&self) -> Option<OwnedFd> {
        self.wake_rx
            .as_ref()
            .and_then(|rx| rx.try_clone().ok().map(Into::into))
    }

    #[cfg(unix)]
    pub fn drain_wakeup_bytes(&mut self) {
        if let Some(rx) = &mut self.wake_rx {
            let mut tmp = [0u8; 64];
            while matches!(rx.read(&mut tmp), Ok(n) if n > 0) {}
        }
    }

    #[must_use]
    pub fn with_prod_danger(mut self, prod_danger: bool) -> Self {
        self.prod_danger = prod_danger;
        self
    }

    #[cfg(target_os = "linux")]
    pub fn write_input(&mut self, bytes: &[u8]) -> Result<()> {
        if self.read_only || bytes.is_empty() {
            return Ok(());
        }
        self.writer.write_all(bytes)?;
        self.writer.flush()?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let _ = self.pty.resize(cols, rows);
        if let Ok(mut guard) = self.vt.lock() {
            guard.resize(usize::from(cols), usize::from(rows));
        }
        self.dirty.store(true, Ordering::SeqCst);
    }
}

fn dispatch_vt_event_to_bus(bus: &KoraBusClient, pane_id: &str, ev: VtEvent) {
    match ev {
        VtEvent::Bell => {
            let _ = bus.send_fire_and_forget(BusMessage::AlertNotify {
                pane_id: pane_id.into(),
                kind: AlertKind::Bell,
                summary: "KoraShell Bell".into(),
                body: format!("Pane {pane_id} rang bell"),
            });
        }
        VtEvent::Progress(p) => {
            let st = match p.state {
                0 => ProgressState::Cleared,
                2 => ProgressState::Error,
                3 => ProgressState::Indeterminate,
                _ => ProgressState::Normal,
            };
            let _ = bus.send_fire_and_forget(BusMessage::ProgressUpdate {
                pane_id: pane_id.into(),
                title: "KoraShell".into(),
                percent: p.percent,
                state: st,
            });
        }
        VtEvent::CommandFinished(block)
            if block.duration_ms >= 5000 || block.exit_code.unwrap_or(0) != 0 =>
        {
            let _ = bus.send_fire_and_forget(BusMessage::CommandFinished {
                pane_id: pane_id.into(),
                command: block.command,
                exit_code: block.exit_code.unwrap_or(0),
                duration_secs: block.duration_ms / 1000,
            });
        }
        _ => {}
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn real_linux_pty_runs_echo_and_captures_output_into_kora_vt() {
        let args = vec!["-c".into(), "echo KORA_PTY_LIVE_OK".into()];
        let sess = PtyTerminalSession::spawn_local_shell(
            "test-pty",
            80,
            24,
            None,
            Some(("/bin/sh", &args)),
        )
        .unwrap();
        for _ in 0..40 {
            if sess.exited.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let guard = sess.vt.lock().unwrap();
        let screen: String = guard
            .grid()
            .iter()
            .map(|r| r.to_trimmed_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            screen.contains("KORA_PTY_LIVE_OK"),
            "PTY output missing from kora-vt grid: {screen}"
        );
    }
}
