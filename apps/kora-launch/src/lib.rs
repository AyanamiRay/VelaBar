//! KoraLaunch (`kora-launch` / `klaunch`) — Pure-Wayland `Overlay` launcher with
//! `nucleo-matcher` + Chinese Pinyin search, shared `mmap` `icons.atlas`, multi-mode
//! prefixes (`@` SSH, `:` Clipboard, `/` Windows, `=` Calculator, `?` KoraAI, `>` Session),
//! `systemd-run --user --scope` app spawning, and `0 SHM` when hidden.

#![forbid(unsafe_code)]

pub mod cli;
pub mod wayland_app;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use kora_theme::pinyin;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LauncherMode {
    Apps,
    SshHost,
    Clipboard,
    Windows,
    Calculator,
    QuickAi,
    PowerSession,
}

/// Parse the leading multi-mode prefix (`@`, `:`, `/`, `=`, `?`, `>`) and return `(mode, rest)`.
#[must_use]
pub fn parse_query_mode(raw: &str) -> (LauncherMode, &str) {
    let trimmed = raw.trim_start();
    if let Some(rest) = trimmed.strip_prefix('@') {
        (LauncherMode::SshHost, rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix(':') {
        (LauncherMode::Clipboard, rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix('/') {
        (LauncherMode::Windows, rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix('=') {
        (LauncherMode::Calculator, rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix('?') {
        (LauncherMode::QuickAi, rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix('>') {
        (LauncherMode::PowerSession, rest.trim())
    } else {
        (LauncherMode::Apps, trimmed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopApp {
    pub id: String,
    pub name: String,
    pub exec: String,
    pub icon: String,
    pub keywords: String,
}

/// Scan standard XDG application directories for launchable `.desktop` files.
#[must_use]
pub fn scan_desktop_entries(extra_dirs: &[PathBuf]) -> Vec<DesktopApp> {
    let mut dirs = extra_dirs.to_vec();
    if dirs.is_empty() {
        dirs.push(PathBuf::from("/usr/share/applications"));
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(PathBuf::from(home).join(".local/share/applications"));
        }
    }

    let mut out = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) != Some("desktop") {
                continue;
            }
            if let Some(app) = parse_desktop_file(&p) {
                out.push(app);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn parse_desktop_file(path: &Path) -> Option<DesktopApp> {
    let raw = std::fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut name = String::new();
    let mut exec = String::new();
    let mut icon = String::new();
    let mut keywords = String::new();
    let mut hidden = false;

    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            in_entry = t == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((k, v)) = t.split_once('=') else {
            continue;
        };
        match k.trim() {
            "Name" if name.is_empty() => name = v.trim().to_string(),
            "Exec" => exec = strip_desktop_field_codes(v.trim()),
            "Icon" => icon = v.trim().to_string(),
            "Keywords" => keywords = v.trim().to_string(),
            "NoDisplay" | "Hidden" if v.trim().eq_ignore_ascii_case("true") => hidden = true,
            _ => {}
        }
    }
    if hidden || name.is_empty() || exec.is_empty() {
        return None;
    }
    let id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&name)
        .to_string();
    Some(DesktopApp {
        id,
        name,
        exec,
        icon,
        keywords,
    })
}

fn strip_desktop_field_codes(raw: &str) -> String {
    raw.split_whitespace()
        .filter(|tok| {
            !matches!(
                *tok,
                "%f" | "%F" | "%u" | "%U" | "%d" | "%D" | "%n" | "%N" | "%i" | "%c" | "%k" | "%v" | "%m"
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Fuzzy-rank desktop applications using `nucleo-matcher` plus Chinese Pinyin matching.
#[must_use]
pub fn rank_apps<'a>(apps: &'a [DesktopApp], query: &str) -> Vec<&'a DesktopApp> {
    let q = query.trim();
    if q.is_empty() {
        return apps.iter().take(20).collect();
    }
    let mut matcher = Matcher::new(Config::DEFAULT);
    let pat = Pattern::parse(q, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();

    let mut scored: Vec<(u32, &DesktopApp)> = apps
        .iter()
        .filter_map(|app| {
            let haystack = format!("{} {} {}", app.name, app.id, app.keywords);
            let nucleo_score = pat.score(Utf32Str::new(&haystack, &mut buf), &mut matcher);
            let q_lower = q.to_ascii_lowercase();
            let pinyin_hit = pinyin::pinyin_initials(&app.name).contains(&q_lower)
                || pinyin::pinyin_full(&app.name).contains(&q_lower);
            match (nucleo_score, pinyin_hit) {
                (Some(s), true) => Some((s.saturating_add(120), app)),
                (Some(s), false) => Some((s, app)),
                (None, true) => Some((100, app)),
                (None, false) => None,
            }
        })
        .collect();
    scored.sort_by_key(|(s, _)| std::cmp::Reverse(*s));
    scored.into_iter().take(20).map(|(_, a)| a).collect()
}

/// Built-in arithmetic & radix calculator for the `=` launcher prefix.
#[derive(Debug, Clone, PartialEq)]
pub struct CalcResult {
    pub value: f64,
    pub formatted: String,
    pub hex: Option<String>,
    pub binary: Option<String>,
}

/// Evaluate safe arithmetic expressions (`+ - * / ^ ( )`, `0x` hex, `0b` bin, `sqrt(...)`).
pub fn eval_calc(expr: &str) -> Result<CalcResult> {
    let tokens = tokenize_calc(expr)?;
    let mut pos = 0;
    let value = parse_add_sub(&tokens, &mut pos)?;
    if pos != tokens.len() {
        bail!("unexpected trailing token in expression");
    }
    if !value.is_finite() {
        bail!("non-finite result");
    }
    let is_int = value.fract().abs() < 1e-9 && value.abs() < (i64::MAX as f64);
    let (formatted, hex, binary) = if is_int {
        let iv = value.round() as i64;
        (
            iv.to_string(),
            Some(format!("0x{:X}", iv)),
            Some(format!("0b{:b}", iv)),
        )
    } else {
        (format!("{value:.6}").trim_end_matches('0').trim_end_matches('.').to_string(), None, None)
    };
    Ok(CalcResult {
        value,
        formatted,
        hex,
        binary,
    })
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(f64),
    Plus,
    Minus,
    Star,
    Slash,
    Caret,
    LParen,
    RParen,
    Sqrt,
}

fn tokenize_calc(input: &str) -> Result<Vec<Tok>> {
    let mut out = Vec::new();
    let mut chars = input.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        if ch.is_whitespace() {
            continue;
        }
        match ch {
            '+' => out.push(Tok::Plus),
            '-' => out.push(Tok::Minus),
            '*' => out.push(Tok::Star),
            '/' => out.push(Tok::Slash),
            '^' => out.push(Tok::Caret),
            '(' => out.push(Tok::LParen),
            ')' => out.push(Tok::RParen),
            '0'..='9' | '.' => {
                let rest = &input[i..];
                if rest.starts_with("0x") || rest.starts_with("0X") {
                    let _ = chars.next(); // consume 'x'
                    let mut end = i + 2;
                    while let Some(&(ni, nc)) = chars.peek() {
                        if nc.is_ascii_hexdigit() {
                            end = ni + nc.len_utf8();
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    let v = u64::from_str_radix(&input[i + 2..end], 16)
                        .context("invalid hex literal")?;
                    out.push(Tok::Num(v as f64));
                } else if rest.starts_with("0b") || rest.starts_with("0B") {
                    let _ = chars.next(); // consume 'b'
                    let mut end = i + 2;
                    while let Some(&(ni, nc)) = chars.peek() {
                        if matches!(nc, '0' | '1') {
                            end = ni + nc.len_utf8();
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    let v = u64::from_str_radix(&input[i + 2..end], 2)
                        .context("invalid binary literal")?;
                    out.push(Tok::Num(v as f64));
                } else {
                    let mut end = i + ch.len_utf8();
                    while let Some(&(ni, nc)) = chars.peek() {
                        if nc.is_ascii_digit() || nc == '.' {
                            end = ni + nc.len_utf8();
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    let v: f64 = input[i..end].parse().context("invalid number")?;
                    out.push(Tok::Num(v));
                }
            }
            'a'..='z' | 'A'..='Z' => {
                let mut end = i + ch.len_utf8();
                while let Some(&(ni, nc)) = chars.peek() {
                    if nc.is_ascii_alphabetic() {
                        end = ni + nc.len_utf8();
                        chars.next();
                    } else {
                        break;
                    }
                }
                let ident = input[i..end].to_ascii_lowercase();
                match ident.as_str() {
                    "sqrt" => out.push(Tok::Sqrt),
                    "pi" => out.push(Tok::Num(std::f64::consts::PI)),
                    "e" => out.push(Tok::Num(std::f64::consts::E)),
                    _ => bail!("unknown identifier '{ident}'"),
                }
            }
            _ => bail!("unexpected char '{ch}'"),
        }
    }
    Ok(out)
}

fn parse_add_sub(toks: &[Tok], pos: &mut usize) -> Result<f64> {
    let mut lhs = parse_mul_div(toks, pos)?;
    while let Some(t) = toks.get(*pos) {
        match t {
            Tok::Plus => { *pos += 1; lhs += parse_mul_div(toks, pos)?; }
            Tok::Minus => { *pos += 1; lhs -= parse_mul_div(toks, pos)?; }
            _ => break,
        }
    }
    Ok(lhs)
}

fn parse_mul_div(toks: &[Tok], pos: &mut usize) -> Result<f64> {
    let mut lhs = parse_pow(toks, pos)?;
    while let Some(t) = toks.get(*pos) {
        match t {
            Tok::Star => { *pos += 1; lhs *= parse_pow(toks, pos)?; }
            Tok::Slash => {
                *pos += 1;
                let rhs = parse_pow(toks, pos)?;
                if rhs == 0.0 { bail!("division by zero"); }
                lhs /= rhs;
            }
            _ => break,
        }
    }
    Ok(lhs)
}

fn parse_pow(toks: &[Tok], pos: &mut usize) -> Result<f64> {
    let base = parse_unary(toks, pos)?;
    if matches!(toks.get(*pos), Some(Tok::Caret)) {
        *pos += 1;
        let exp = parse_pow(toks, pos)?;
        return Ok(base.powf(exp));
    }
    Ok(base)
}

fn parse_unary(toks: &[Tok], pos: &mut usize) -> Result<f64> {
    match toks.get(*pos) {
        Some(Tok::Plus) => { *pos += 1; parse_unary(toks, pos) }
        Some(Tok::Minus) => { *pos += 1; Ok(-parse_unary(toks, pos)?) }
        Some(Tok::Sqrt) => { *pos += 1; Ok(parse_unary(toks, pos)?.sqrt()) }
        Some(Tok::LParen) => {
            *pos += 1;
            let v = parse_add_sub(toks, pos)?;
            if !matches!(toks.get(*pos), Some(Tok::RParen)) {
                bail!("missing ')'");
            }
            *pos += 1;
            Ok(v)
        }
        Some(Tok::Num(n)) => { *pos += 1; Ok(*n) }
        _ => bail!("expected expression"),
    }
}

/// Tokenize a `.desktop` `Exec` command respecting single & double quotes.
#[must_use]
pub fn split_exec_tokens(exec_line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in exec_line.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if matches!(ch, '"' | '\'') => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Spawn a desktop command inside `systemd-run --user --scope --slice=app.slice` (when active)
/// and reap the immediate child on a background thread so zero zombies accumulate.
pub fn launch_detached(exec_line: &str) -> Result<()> {
    let tokens = split_exec_tokens(exec_line);
    let Some((prog, args)) = tokens.split_first() else {
        bail!("empty Exec command");
    };
    let systemd_alive = std::env::var_os("XDG_RUNTIME_DIR")
        .is_some_and(|d| Path::new(&d).join("systemd/private").exists());

    if systemd_alive {
        if let Ok(mut child) = Command::new("systemd-run")
            .args(["--user", "--scope", "--slice=app.slice", "--", prog])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            let _ = std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(());
        }
    }
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("launching '{prog}'"))?;
    let _ = std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_mode_prefixes_calculator_and_pinyin_ranking_work() {
        assert_eq!(parse_query_mode("@prod-web"), (LauncherMode::SshHost, "prod-web"));
        assert_eq!(parse_query_mode("=0xFF + 1"), (LauncherMode::Calculator, "0xFF + 1"));
        assert_eq!(parse_query_mode("?explain oom"), (LauncherMode::QuickAi, "explain oom"));

        let c = eval_calc("0xFF + sqrt(16) * 2").unwrap();
        assert_eq!(c.formatted, "263");
        assert_eq!(c.hex.as_deref(), Some("0x107"));

        let apps = vec![
            DesktopApp {
                id: "wechat".into(),
                name: "微信".into(),
                exec: "wechat".into(),
                icon: "wechat".into(),
                keywords: "chat".into(),
            },
            DesktopApp {
                id: "firefox".into(),
                name: "Firefox".into(),
                exec: "firefox".into(),
                icon: "firefox".into(),
                keywords: "browser".into(),
            },
        ];
        let ranked = rank_apps(&apps, "wx");
        assert_eq!(ranked.first().map(|a| a.id.as_str()), Some("wechat"));
    }
}
