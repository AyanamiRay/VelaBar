//! Interactive live-preview terminal configurator (`sp tui`).
//!
//! Uses safe `rustix::termios` raw mode (zero `unsafe`, zero extra crates) so every
//! keystroke persists to `settings.toml` and hot-reloads the running taskbar live!

use std::io::{self, IsTerminal, Read, Write};
use std::time::Duration;

use anyhow::Result;
use owo_colors::OwoColorize;
use sp_core::ipc::{self, IpcRequest};
use sp_core::paths::AppPaths;
use sp_core::settings::{self, Resolver, SettingsFile, TypedValue};
use sp_panel::theme::Theme;

use crate::boot_ui;

const SCALE_PRESETS: &[&str] = &["auto", "1.0", "1.25", "1.5", "1.75", "2.0"];

#[derive(Clone, Copy)]
enum ControlKind {
    Bool,
    U16Step { min: u16, max: u16, step: u16 },
    Enum(&'static [&'static str]),
    Theme,
    Scale,
}

struct TuiRow {
    label: &'static str,
    key: &'static str,
    kind: ControlKind,
}

const ROWS: &[TuiRow] = &[
    TuiRow { label: "Panel Position", key: "panel.position", kind: ControlKind::Enum(&["bottom", "top"]) },
    TuiRow { label: "Color Theme", key: "panel.theme", kind: ControlKind::Theme },
    TuiRow { label: "Floating Dock", key: "panel.floating", kind: ControlKind::Bool },
    TuiRow { label: "Auto-Hide Mode", key: "panel.autohide", kind: ControlKind::Enum(&["never", "always", "intellihide"]) },
    TuiRow { label: "Active Indicator", key: "panel.indicator_style", kind: ControlKind::Enum(&["underline", "pill", "dot"]) },
    TuiRow { label: "Panel Height (px)", key: "panel.height", kind: ControlKind::U16Step { min: 24, max: 64, step: 2 } },
    TuiRow { label: "Corner Radius (px)", key: "panel.radius", kind: ControlKind::U16Step { min: 0, max: 20, step: 1 } },
    TuiRow { label: "Opacity (%)", key: "panel.opacity", kind: ControlKind::U16Step { min: 50, max: 100, step: 4 } },
    TuiRow { label: "Font Size (px)", key: "panel.font_size", kind: ControlKind::U16Step { min: 10, max: 24, step: 1 } },
    TuiRow { label: "HiDPI Scale", key: "panel.scale", kind: ControlKind::Scale },
    TuiRow { label: "Smooth Animations", key: "panel.animations", kind: ControlKind::Bool },
    TuiRow { label: "Hover Tooltips", key: "panel.show_tooltips", kind: ControlKind::Bool },
    TuiRow { label: "System Tray", key: "panel.show_tray", kind: ControlKind::Bool },
    TuiRow { label: "CPU/RAM Monitor", key: "panel.show_sysmon", kind: ControlKind::Bool },
    TuiRow { label: "Workspaces", key: "panel.show_workspaces", kind: ControlKind::Bool },
    TuiRow { label: "Clock Seconds", key: "clock.show_seconds", kind: ControlKind::Bool },
];

pub fn run() -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        anyhow::bail!("`sp tui` requires an interactive terminal (TTY). Use `sp settings set <key> <value>` for non-interactive scripts.");
    }

    let paths = AppPaths::discover()?;
    let themes = Theme::list_available(&paths.themes_dir());
    let mut selected = 0usize;
    let mut status_msg = String::from("↑↓ navigate · ←→/Enter adjust (live hot-reload) · q quit");

    #[cfg(unix)]
    let _guard = RawModeGuard::enter()?;

    let mut stdin = io::stdin();
    let mut stdout = io::stdout();

    loop {
        let resolver = Resolver::from_process()?;
        draw_screen(&mut stdout, &resolver, selected, &status_msg)?;

        let Some(key) = read_key(&mut stdin)? else {
            break;
        };

        match key {
            Key::Quit => break,
            Key::Up => {
                selected = if selected == 0 {
                    ROWS.len() - 1
                } else {
                    selected - 1
                };
            }
            Key::Down => {
                selected = (selected + 1) % ROWS.len();
            }
            Key::Left | Key::Right | Key::Enter => {
                let dir: i32 = if matches!(key, Key::Left) { -1 } else { 1 };
                let row = &ROWS[selected];
                let current = resolver.resolve(row.key)?.value;
                let next_val = step_value(row.kind, &current, dir, &themes);
                let def = settings::require_def(row.key)?;
                let mut file = SettingsFile::load_default()?;
                file.set(def, next_val.clone());
                file.save()?;
                let reloaded = ipc::send_request(
                    &paths.socket_path(),
                    &IpcRequest::Reload,
                    Duration::from_secs(2),
                )
                .is_ok();
                status_msg = format!(
                    "Saved {} = {}{}",
                    row.key,
                    next_val.to_raw(),
                    if reloaded { " (live reloaded)" } else { " (panel not running)" }
                );
            }
        }
    }

    // Clear alternate-feel screen & show cursor cleanly
    write!(stdout, "\x1b[?25h\x1b[2J\x1b[H")?;
    stdout.flush()?;
    Ok(())
}

fn draw_screen(
    out: &mut impl Write,
    resolver: &Resolver,
    selected: usize,
    status_msg: &str,
) -> Result<()> {
    write!(out, "\x1b[?25l\x1b[2J\x1b[H")?;
    write!(
        out,
        "\r\n  {} {}  {}\r\n",
        "✻".cyan().bold(),
        boot_ui::wordmark(),
        "Interactive Live Configurator".dimmed()
    )?;
    write!(
        out,
        "  {}\r\n\r\n",
        "Changes save to settings.toml and hot-reload your taskbar immediately.".dimmed()
    )?;

    for (i, row) in ROWS.iter().enumerate() {
        let val = resolver
            .resolve(row.key)
            .map(|r| r.value.to_raw())
            .unwrap_or_default();
        if i == selected {
            write!(
                out,
                "  {} {:<22}  {} {} {}\r\n",
                "▸".cyan().bold(),
                row.label.bold(),
                "‹".cyan(),
                val.cyan().bold(),
                "›".cyan()
            )?;
        } else {
            write!(
                out,
                "    {:<22}    {}\r\n",
                row.label.dimmed(),
                val
            )?;
        }
    }

    write!(out, "\r\n  {}\r\n", status_msg.dimmed())?;
    out.flush()?;
    Ok(())
}

fn step_value(kind: ControlKind, cur: &TypedValue, dir: i32, themes: &[String]) -> TypedValue {
    match kind {
        ControlKind::Bool => TypedValue::Bool(!cur.as_bool().unwrap_or(false)),
        ControlKind::U16Step { min, max, step } => {
            let v = i32::from(cur.as_u16().unwrap_or(min));
            let next = (v + dir * i32::from(step)).clamp(i32::from(min), i32::from(max)) as u16;
            TypedValue::U16(next)
        }
        ControlKind::Enum(opts) => {
            let s = cur.as_str().unwrap_or(opts[0]);
            let idx = opts.iter().position(|&o| o == s).unwrap_or(0) as i32;
            let next = (idx + dir).rem_euclid(opts.len() as i32) as usize;
            TypedValue::String(opts[next].to_string())
        }
        ControlKind::Theme => {
            let s = cur.as_str().unwrap_or("smooth-dark");
            let idx = themes
                .iter()
                .position(|t| t.eq_ignore_ascii_case(s))
                .unwrap_or(0) as i32;
            let next = (idx + dir).rem_euclid(themes.len().max(1) as i32) as usize;
            TypedValue::String(
                themes
                    .get(next)
                    .cloned()
                    .unwrap_or_else(|| "smooth-dark".into()),
            )
        }
        ControlKind::Scale => {
            let s = cur.as_str().unwrap_or("auto");
            let idx = SCALE_PRESETS.iter().position(|&p| p == s).unwrap_or(0) as i32;
            let next = (idx + dir).rem_euclid(SCALE_PRESETS.len() as i32) as usize;
            TypedValue::String(SCALE_PRESETS[next].to_string())
        }
    }
}

enum Key {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Quit,
}

fn read_key(stdin: &mut io::Stdin) -> Result<Option<Key>> {
    let mut buf = [0u8; 1];
    loop {
        if stdin.read(&mut buf)? == 0 {
            return Ok(None);
        }
        match buf[0] {
            b'q' | b'Q' | 3 => return Ok(Some(Key::Quit)),
            b'k' | b'K' => return Ok(Some(Key::Up)),
            b'j' | b'J' => return Ok(Some(Key::Down)),
            b'h' | b'H' => return Ok(Some(Key::Left)),
            b'l' | b'L' => return Ok(Some(Key::Right)),
            b'\r' | b'\n' | b' ' => return Ok(Some(Key::Enter)),
            0x1b => {
                let mut seq = [0u8; 2];
                if stdin.read(&mut seq[0..1])? == 0 {
                    return Ok(Some(Key::Quit));
                }
                if seq[0] == b'[' {
                    if stdin.read(&mut seq[1..2])? == 0 {
                        return Ok(Some(Key::Quit));
                    }
                    match seq[1] {
                        b'A' => return Ok(Some(Key::Up)),
                        b'B' => return Ok(Some(Key::Down)),
                        b'C' => return Ok(Some(Key::Right)),
                        b'D' => return Ok(Some(Key::Left)),
                        _ => {}
                    }
                } else {
                    return Ok(Some(Key::Quit));
                }
            }
            _ => {}
        }
    }
}

#[cfg(unix)]
struct RawModeGuard {
    orig: rustix::termios::Termios,
}

#[cfg(unix)]
impl RawModeGuard {
    fn enter() -> Result<Self> {
        use rustix::termios::{tcgetattr, tcsetattr, OptionalActions};
        let stdin = io::stdin();
        let orig = tcgetattr(&stdin)?;
        let mut raw = orig.clone();
        raw.make_raw();
        tcsetattr(&stdin, OptionalActions::Now, &raw)?;
        Ok(Self { orig })
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        use rustix::termios::{tcsetattr, OptionalActions};
        let stdin = io::stdin();
        let _ = tcsetattr(&stdin, OptionalActions::Now, &self.orig);
    }
}
