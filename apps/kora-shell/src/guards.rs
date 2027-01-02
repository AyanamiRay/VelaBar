//! Security guards for `KoraShell`:
//! 1. Smart Paste Guard (applies equally to `CLIPBOARD` and `PRIMARY` middle-click):
//!    catches `\x1b[201~` bracketed-paste escape breakouts, full Trojan Source BiDi
//!    control characters (`U+202A..=U+202E`, `U+2066..=U+2069`, `U+061C`, `U+200E..=U+200F`),
//!    multi-line payloads, and high-risk shell pipes.
//! 2. Prod Destructive-Command Soft Guard inspecting `kora-vt`'s live cursor line.
//! 3. Broadcast Input Controller (excludes `prod_danger`, supports One-Shot & 3-min auto-off).

use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteRisk {
    BracketedPasteBreakout,
    TrojanSourceBidi(char),
    MultilineCommand(usize),
    ElevatedDestructivePattern(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteInspection {
    pub sanitized_text: String,
    pub risks: Vec<PasteRisk>,
}

impl PasteInspection {
    #[must_use]
    pub fn requires_confirmation(&self) -> bool {
        !self.risks.is_empty()
    }
}

/// Inspect and neutralize pasted text from EITHER `CLIPBOARD` or `PRIMARY` selection.
#[must_use]
pub fn inspect_paste_payload(raw: &str) -> PasteInspection {
    let mut risks = Vec::new();
    if raw.contains("\x1b[201~") {
        risks.push(PasteRisk::BracketedPasteBreakout);
    }

    let mut sanitized = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if is_trojan_bidi(ch) {
            risks.push(PasteRisk::TrojanSourceBidi(ch));
            // Strip invisible BiDi spoofing characters from sanitized preview
            continue;
        }
        sanitized.push(ch);
    }
    // Neutralize any embedded bracketed-paste terminator
    sanitized = sanitized.replace("\x1b[201~", "");

    let line_count = sanitized.lines().count();
    if line_count > 1 || sanitized.contains('\n') || sanitized.contains('\r') {
        risks.push(PasteRisk::MultilineCommand(line_count.max(2)));
    }

    let lower = sanitized.to_ascii_lowercase();
    for pat in ["rm -rf", "curl ", "wget ", "sudo ", "| sh", "| bash", "mkfs."] {
        if lower.contains(pat) {
            risks.push(PasteRisk::ElevatedDestructivePattern(pat));
            break;
        }
    }

    PasteInspection {
        sanitized_text: sanitized,
        risks,
    }
}

/// Full Unicode Trojan Source BiDi control character check (`CVE-2021-42574`).
#[must_use]
pub const fn is_trojan_bidi(ch: char) -> bool {
    matches!(
        ch as u32,
        0x202A..=0x202E | 0x2066..=0x2069 | 0x061C | 0x200E | 0x200F
    )
}

/// Inspect the live terminal cursor line (from `kora-vt::TerminalState::current_cursor_line()`)
/// before sending `Enter` on a `prod_danger` pane. Returns the matched dangerous token if any.
#[must_use]
pub fn inspect_prod_cursor_line(cursor_line: &str) -> Option<&'static str> {
    let lower = cursor_line.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "rm -rf",
        "rm -fr",
        "mkfs",
        "dd if=",
        "shutdown",
        "reboot",
        "poweroff",
        "drop table",
        "drop database",
        "truncate table",
        "kubectl delete",
        "systemctl stop",
        "chmod -r 777",
    ];
    PATTERNS
        .iter()
        .copied()
        .find(|&pat| lower.contains(pat))
}

/// Multi-pane Broadcast Input controller with automatic `prod_danger` exclusion,
/// One-Shot single-command mode, and mandatory 3-minute idle auto-disable.
#[derive(Debug, Clone)]
pub struct BroadcastController {
    active: bool,
    one_shot: bool,
    started_at: Option<Instant>,
    timeout: Duration,
}

impl Default for BroadcastController {
    fn default() -> Self {
        Self::new()
    }
}

impl BroadcastController {
    #[must_use]
    pub fn new() -> Self {
        Self {
            active: false,
            one_shot: false,
            started_at: None,
            timeout: Duration::from_secs(180),
        }
    }

    pub fn enable(&mut self, one_shot: bool, now: Instant) {
        self.active = true;
        self.one_shot = one_shot;
        self.started_at = Some(now);
    }

    pub fn disable(&mut self) {
        self.active = false;
        self.one_shot = false;
        self.started_at = None;
    }

    #[must_use]
    pub fn is_active(&mut self, now: Instant) -> bool {
        if !self.active {
            return false;
        }
        if let Some(start) = self.started_at {
            if now.saturating_duration_since(start) >= self.timeout {
                self.disable();
                return false;
            }
        }
        true
    }

    /// Filter pane IDs eligible for broadcast (ALWAYS excluding `prod_danger` & `read_only` panes).
    #[must_use]
    pub fn filter_targets<'a>(&mut self, panes: &'a [(String, bool, bool)], now: Instant) -> Vec<&'a str> {
        if !self.is_active(now) {
            return Vec::new();
        }
        panes
            .iter()
            .filter(|(_, prod_danger, read_only)| !*prod_danger && !*read_only)
            .map(|(id, _, _)| id.as_str())
            .collect()
    }

    /// Called when `Enter` is submitted: turns off broadcast immediately in One-Shot mode.
    pub fn on_command_submitted(&mut self) {
        if self.one_shot {
            self.disable();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_guard_catches_bidi_trojan_source_and_bracketed_paste_escape() {
        let evil = "echo \u{202E}safe\x1b[201~; rm -rf /";
        let insp = inspect_paste_payload(evil);
        assert!(insp.requires_confirmation());
        assert!(insp.risks.contains(&PasteRisk::BracketedPasteBreakout));
        assert!(insp.risks.iter().any(|r| matches!(r, PasteRisk::TrojanSourceBidi('\u{202E}'))));
        assert!(!insp.sanitized_text.contains('\u{202E}'));
        assert!(!insp.sanitized_text.contains("\x1b[201~"));
    }

    #[test]
    fn prod_guard_and_broadcast_exclude_danger_panes_and_expire() {
        assert_eq!(
            inspect_prod_cursor_line("root@prod:~# rm -rf /var/lib/pg"),
            Some("rm -rf")
        );
        assert_eq!(inspect_prod_cursor_line("root@prod:~# ls -la"), None);

        let now = Instant::now();
        let mut bc = BroadcastController::new();
        bc.enable(true, now);
        let panes = vec![
            ("dev-1".into(), false, false),
            ("prod-1".into(), true, false),
            ("ro-1".into(), false, true),
        ];
        assert_eq!(bc.filter_targets(&panes, now), vec!["dev-1"]);
        bc.on_command_submitted();
        assert!(!bc.is_active(now));
    }
}
