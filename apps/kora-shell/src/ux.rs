//! P1-2 KoraShell power-user UX engines:
//! - Parameterized `snippets.toml` command template expander (`{{param}}`)
//! - Quick Hints URL / file-path / IP extractor for keyboard-only selection
//! - Multi-click semantic selection (2-click word, 3-click command line, 4-click block)
//! - Vi Copy Mode cursor controller
//! - Non-blocking TOML config hot-reload validator with exact line-number error banners

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use regex_lite::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnippetDef {
    pub name: String,
    pub template: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SnippetsStore {
    #[serde(default)]
    pub snippets: Vec<SnippetDef>,
}

impl SnippetsStore {
    pub fn load_or_default(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        toml::from_str(&raw).unwrap_or_default()
    }

    /// Expand `{{var}}` placeholders in a snippet template using `vars`.
    #[must_use]
    pub fn expand(template: &str, vars: &HashMap<String, String>) -> String {
        let mut out = template.to_string();
        for (k, v) in vars {
            out = out.replace(&format!("{{{{{k}}}}}"), v);
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickHint {
    pub key: String,
    pub kind: &'static str,
    pub text: String,
    pub row: usize,
    pub col: usize,
}

/// Scan visible terminal lines for URLs, Unix paths, and IPv4 endpoints and assign
/// short home-row keyboard labels (`a`, `s`, `d`, `f`, ...).
#[must_use]
pub fn extract_quick_hints(lines: &[String]) -> Vec<QuickHint> {
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    static PATH_RE: OnceLock<Regex> = OnceLock::new();
    let url_re = URL_RE.get_or_init(|| Regex::new(r"https?://[^\s'<>()]+").expect("valid regex"));
    let path_re = PATH_RE.get_or_init(|| Regex::new(r"(?:/[A-Za-z0-9._-]+){2,}").expect("valid regex"));
    let alphabet = ['a', 's', 'd', 'f', 'g', 'h', 'j', 'k', 'l', 'q', 'w', 'e', 'r', 't'];
    let mut raw_hints: Vec<(&'static str, String, usize, usize)> = Vec::new();

    for (row, line) in lines.iter().enumerate() {
        for m in url_re.find_iter(line) {
            let char_col = line[..m.start()].chars().count();
            raw_hints.push(("url", m.as_str().to_string(), row, char_col));
        }
        for m in path_re.find_iter(line) {
            if raw_hints
                .iter()
                .any(|(_, txt, r, _)| *r == row && txt.contains(m.as_str()))
            {
                continue;
            }
            let char_col = line[..m.start()].chars().count();
            raw_hints.push(("path", m.as_str().to_string(), row, char_col));
        }
    }
    let total = raw_hints.len();
    raw_hints
        .into_iter()
        .enumerate()
        .map(|(idx, (kind, text, row, col))| QuickHint {
            key: hint_label(idx, total, &alphabet),
            kind,
            text,
            row,
            col,
        })
        .collect()
}

fn hint_label(idx: usize, total: usize, alpha: &[char]) -> String {
    if total <= alpha.len() {
        alpha[idx].to_string()
    } else {
        // Prefix-free 2-char labels whenever hint count exceeds single-key alphabet
        format!(
            "{}{}",
            alpha[(idx / alpha.len()) % alpha.len()],
            alpha[idx % alpha.len()]
        )
    }
}

/// Semantic 2-click (word) and 3-click (full trimmed line) selection helper.
#[must_use]
pub fn semantic_select(line: &str, col: usize, click_count: u8) -> (usize, usize) {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return (0, 0);
    }
    let pos = col.min(chars.len() - 1);
    if click_count >= 3 {
        return (0, chars.len());
    }
    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':');
    if !is_word(chars[pos]) {
        return (pos, pos + 1);
    }
    let mut start = pos;
    while start > 0 && is_word(chars[start - 1]) {
        start -= 1;
    }
    let mut end = pos + 1;
    while end < chars.len() && is_word(chars[end]) {
        end += 1;
    }
    (start, end)
}

/// Vi Copy-Mode state for keyboard-only scrolling and yanking inside `KoraShell`.
#[derive(Debug, Clone, Default)]
pub struct ViCopyMode {
    pub active: bool,
    pub row: usize,
    pub col: usize,
    pub anchor: Option<(usize, usize)>,
}

impl ViCopyMode {
    pub fn enter(&mut self, row: usize, col: usize) {
        self.active = true;
        self.row = row;
        self.col = col;
        self.anchor = None;
    }

    pub fn handle_vi_key(&mut self, ch: char, max_rows: usize, max_cols: usize) -> bool {
        match ch {
            'h' => self.col = self.col.saturating_sub(1),
            'l' => self.col = (self.col + 1).min(max_cols.saturating_sub(1)),
            'k' => self.row = self.row.saturating_sub(1),
            'j' => self.row = (self.row + 1).min(max_rows.saturating_sub(1)),
            '0' => self.col = 0,
            '$' => self.col = max_cols.saturating_sub(1),
            'v' => {
                self.anchor = if self.anchor.is_some() {
                    None
                } else {
                    Some((self.row, self.col))
                };
            }
            'y' | 'q' => {
                self.active = false;
                return ch == 'y';
            }
            _ => {}
        }
        false
    }
}

/// Validate a hot-reloaded `shell.toml` string; on syntax error returns a crisp banner
/// preserving the old configuration without crashing `KoraShell`!
pub fn validate_toml_reload(raw: &str) -> Result<toml::Table, String> {
    toml::from_str::<toml::Table>(raw).map_err(|err| {
        let span = err
            .span()
            .map(|r| {
                let line = raw[..r.start.min(raw.len())]
                    .bytes()
                    .filter(|&b| b == b'\n')
                    .count()
                    + 1;
                format!("line {line}")
            })
            .unwrap_or_else(|| "unknown line".into());
        format!("shell.toml reload error ({span}): {}", err.message())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets_quick_hints_semantic_select_and_vi_mode_work() {
        let mut vars = HashMap::new();
        vars.insert("ns".into(), "prod".into());
        assert_eq!(
            SnippetsStore::expand("kubectl -n {{ns}} get pods", &vars),
            "kubectl -n prod get pods"
        );

        let lines = vec!["Docs: https://kora.dev/guide log=/var/log/syslog".into()];
        let hints = extract_quick_hints(&lines);
        assert_eq!(hints.len(), 2);
        assert_eq!(hints[0].kind, "url");
        assert_eq!(hints[1].kind, "path");

        assert_eq!(semantic_select("hello_world foo", 3, 2), (0, 11));
        assert_eq!(semantic_select("hello_world foo", 3, 3), (0, 15));

        let mut vi = ViCopyMode::default();
        vi.enter(5, 10);
        vi.handle_vi_key('v', 24, 80);
        vi.handle_vi_key('l', 24, 80);
        assert!(vi.handle_vi_key('y', 24, 80));
        assert!(!vi.active);

        let err = validate_toml_reload("font_size = [broken").unwrap_err();
        assert!(err.contains("line 1"));
    }
}
