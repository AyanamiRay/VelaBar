//! KoraAI (`kora-ai` / `kai`) — Pure-Wayland right-anchored `Overlay` AI assistant drawer
//! & `?` quick-ask engine (Phase 5).
//!
//! Security & Engineering Guarantees:
//! - Mandatory `kora-redact` pre-send secret & IP redaction with inspectable/removable
//!   `AttachmentPreview` pills before any non-local cloud request leaves the machine.
//! - Multi-provider SSE stream parsing: OpenAI-compatible (DeepSeek / OpenAI / Ollama /
//!   `llama.cpp` / vLLM), Anthropic Claude, and Google Gemini via lazy `ureq`.
//! - Safe `Send to KoraShell`: dispatches `BusMessage::ShellInsertCommand` with trailing
//!   newlines strictly stripped so commands NEVER auto-execute!
//! - Supports `Esc` instant cancellation (`AtomicBool`), offline local Ollama fallback,
//!   Incognito RAM-only mode (wiped immediately on `VaultLockAll`), Screencast Safe-Guard
//!   auto-hide, `ai_history.jsonl` + `nucleo-matcher` search, and `0 SHM` when hidden.

#![forbid(unsafe_code)]

pub mod wayland_app;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use kora_ipc::{BusMessage, KoraBusClient};
use kora_redact::RedactionReport;
use kora_wl::ShmBufferSlot;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    #[default]
    OpenAiCompatible,
    Anthropic,
    Gemini,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    pub provider: ProviderKind,
    pub endpoint: String,
    pub model: String,
    /// Key name stored inside encrypted `kora-vault` (`vault.enc`); NEVER store plaintext keys here!
    pub vault_key_name: String,
    pub ollama_fallback_endpoint: String,
    pub ollama_fallback_model: String,
    pub incognito_default: bool,
    pub redact_ips_for_cloud: bool,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            provider: ProviderKind::OpenAiCompatible,
            endpoint: "http://127.0.0.1:11434/v1/chat/completions".into(),
            model: "qwen2.5-coder:7b".into(),
            vault_key_name: "ai.primary.api_key".into(),
            ollama_fallback_endpoint: "http://127.0.0.1:11434/v1/chat/completions".into(),
            ollama_fallback_model: "qwen2.5-coder:7b".into(),
            incognito_default: false,
            redact_ips_for_cloud: true,
        }
    }
}

impl AiConfig {
    pub fn load_or_default(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        toml::from_str(&raw).unwrap_or_default()
    }

    #[must_use]
    pub fn is_local_endpoint(&self) -> bool {
        let ep = self.endpoint.to_ascii_lowercase();
        ep.starts_with("http://127.0.0.1")
            || ep.starts_with("http://localhost")
            || ep.starts_with("http://[::1]")
    }
}

/// Inspectable & removable context attachment prepared via mandatory `kora-redact` pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentPreview {
    pub source: String,
    pub redacted: RedactionReport,
    pub image_memfd_label: Option<String>,
}

impl AttachmentPreview {
    #[must_use]
    pub fn prepare(source: impl Into<String>, raw_context: &str, is_cloud: bool) -> Self {
        let redacted = kora_redact::redact(raw_context, is_cloud);
        Self {
            source: source.into(),
            redacted,
            image_memfd_label: None,
        }
    }
}

/// Lightweight parsed Markdown block for rendering AI replies with `Copy` & `Send to KoraShell`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownBlock {
    Paragraph(String),
    CodeBlock { lang: String, code: String },
}

#[must_use]
pub fn parse_markdown_blocks(markdown: &str) -> Vec<MarkdownBlock> {
    let mut blocks = Vec::new();
    let mut in_code = false;
    let mut code_lang = String::new();
    let mut cur = String::new();

    for line in markdown.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("```") {
            if !in_code {
                if !cur.trim().is_empty() {
                    blocks.push(MarkdownBlock::Paragraph(cur.trim().to_string()));
                    cur.clear();
                }
                in_code = true;
                code_lang = rest.trim().to_string();
            } else {
                blocks.push(MarkdownBlock::CodeBlock {
                    lang: std::mem::take(&mut code_lang),
                    code: cur.trim_end().to_string(),
                });
                cur.clear();
                in_code = false;
            }
        } else {
            cur.push_str(line);
            cur.push('\n');
        }
    }
    if !cur.trim().is_empty() {
        if in_code {
            blocks.push(MarkdownBlock::CodeBlock {
                lang: code_lang,
                code: cur.trim_end().to_string(),
            });
        } else {
            blocks.push(MarkdownBlock::Paragraph(cur.trim().to_string()));
        }
    }
    blocks
}

/// Strip all trailing CR/LF so `Send to KoraShell` ALWAYS populates the input buffer
/// without EVER auto-executing the command!
#[must_use]
pub fn sanitize_shell_insert_command(code: &str) -> String {
    code.trim().replace(['\r', '\n'], " ; ")
}

/// Dispatch a safe code snippet into `KoraShell` (never auto-Enter).
pub fn send_code_to_shell(bus: &KoraBusClient, code: &str, pane_id: Option<String>) -> Result<()> {
    let safe_cmd = sanitize_shell_insert_command(code);
    if safe_cmd.is_empty() {
        bail!("cannot send empty command to KoraShell");
    }
    bus.send(BusMessage::ShellInsertCommand {
        command: safe_cmd,
        pane_id,
    })?;
    Ok(())
}

/// Parse one Server-Sent Events (`data: ...`) line across OpenAI-compatible, Anthropic, and Gemini.
#[must_use]
pub fn parse_sse_delta(provider: ProviderKind, line: &str) -> Option<String> {
    let data = line.trim().strip_prefix("data:")?.trim();
    if data.is_empty() || data == "[DONE]" {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(data).ok()?;
    match provider {
        ProviderKind::OpenAiCompatible => val
            .pointer("/choices/0/delta/content")
            .and_then(|v| v.as_str())
            .map(String::from),
        ProviderKind::Anthropic => val
            .pointer("/delta/text")
            .and_then(|v| v.as_str())
            .map(String::from),
        ProviderKind::Gemini => val
            .pointer("/candidates/0/content/parts/0/text")
            .and_then(|v| v.as_str())
            .map(String::from),
    }
}

/// Stream a chat completion via lazy `ureq` with `Esc` abort checking and offline Ollama fallback.
pub fn stream_completion(
    cfg: &AiConfig,
    api_key: Option<&str>,
    prompt: &str,
    cancel: &AtomicBool,
    mut on_delta: impl FnMut(&str),
) -> Result<String> {
    let attempt = stream_openai_endpoint(&cfg.endpoint, &cfg.model, cfg.provider, api_key, prompt, cancel, &mut on_delta);
    match attempt {
        Ok(full) => Ok(full),
        Err(primary_err) if !cfg.is_local_endpoint() && !cancel.load(Ordering::SeqCst) => {
            tracing::warn!(?primary_err, "primary AI endpoint unreachable; falling back to local Ollama");
            stream_openai_endpoint(
                &cfg.ollama_fallback_endpoint,
                &cfg.ollama_fallback_model,
                ProviderKind::OpenAiCompatible,
                None,
                prompt,
                cancel,
                &mut on_delta,
            )
            .with_context(|| format!("primary failed ({primary_err}) and local Ollama fallback also failed"))
        }
        Err(err) => Err(err),
    }
}

fn stream_openai_endpoint(
    endpoint: &str,
    model: &str,
    provider: ProviderKind,
    api_key: Option<&str>,
    prompt: &str,
    cancel: &AtomicBool,
    on_delta: &mut impl FnMut(&str),
) -> Result<String> {
    let body = serde_json::json!({
        "model": model,
        "stream": true,
        "messages": [{"role": "user", "content": prompt}],
    });
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .new_agent();
    let mut req = agent
        .post(endpoint)
        .header("Content-Type", "application/json");
    if let Some(key) = api_key {
        if !key.is_empty() {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }
    }
    let payload_str = serde_json::to_string(&body)?;
    let resp = req
        .send(&payload_str)
        .with_context(|| format!("calling AI endpoint {endpoint}"))?;
    let reader = BufReader::new(resp.into_body().into_reader());
    let mut full = String::new();
    for line in reader.lines() {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let line: String = line?;
        if let Some(delta) = parse_sse_delta(provider, &line) {
            on_delta(&delta);
            full.push_str(&delta);
        }
    }
    Ok(full)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryRecord {
    pub prompt: String,
    pub reply: String,
    pub model: String,
}

/// Drawer session controller managing Incognito wipe, `ai_history.jsonl` + `nucleo` search,
/// Screencast Safe-Guard hide, and `0 SHM` release when closed.
pub struct AiDrawerState {
    pub visible: bool,
    pub incognito: bool,
    pub attachment: Option<AttachmentPreview>,
    pub incognito_messages: Vec<(String, String)>,
    pub shm: ShmBufferSlot,
}

impl Default for AiDrawerState {
    fn default() -> Self {
        Self::new(false)
    }
}

impl AiDrawerState {
    #[must_use]
    pub fn new(incognito: bool) -> Self {
        Self {
            visible: false,
            incognito,
            attachment: None,
            incognito_messages: Vec::new(),
            shm: ShmBufferSlot::new(),
        }
    }

    pub fn open(&mut self) {
        self.visible = true;
        self.shm.ensure_size(440, 720);
    }

    pub fn hide(&mut self) {
        self.visible = false;
        self.shm.release_on_hide();
    }

    /// Invoked on `BusMessage::ScreencastState { active: true }` -> immediately hide & drop SHM.
    pub fn on_screencast_active(&mut self, active: bool) {
        if active {
            self.hide();
        }
    }

    /// Invoked on `BusMessage::VaultLockAll` -> wipe all Incognito RAM transcripts & attachments!
    pub fn on_vault_lock_all(&mut self) {
        for (p, r) in &mut self.incognito_messages {
            p.zeroize();
            r.zeroize();
        }
        self.incognito_messages.clear();
        self.attachment = None;
        self.hide();
    }

    pub fn append_history(&mut self, history_path: &Path, rec: HistoryRecord) -> Result<()> {
        if self.incognito {
            self.incognito_messages.push((rec.prompt, rec.reply));
            return Ok(());
        }
        if let Some(parent) = history_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(history_path)?;
        writeln!(f, "{}", serde_json::to_string(&rec)?)?;
        Ok(())
    }

    #[must_use]
    pub fn search_history(history_path: &Path, query: &str) -> Vec<HistoryRecord> {
        let Ok(raw) = std::fs::read_to_string(history_path) else {
            return Vec::new();
        };
        let records: Vec<HistoryRecord> = raw
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        if query.trim().is_empty() {
            return records;
        }
        let mut matcher = Matcher::new(Config::DEFAULT);
        let pat = Pattern::parse(query.trim(), CaseMatching::Ignore, Normalization::Smart);
        let mut buf = Vec::new();
        let mut scored: Vec<(u32, HistoryRecord)> = records
            .into_iter()
            .filter_map(|rec| {
                let hay = format!("{} {}", rec.prompt, rec.reply);
                pat.score(Utf32Str::new(&hay, &mut buf), &mut matcher)
                    .map(|s| (s, rec))
            })
            .collect();
        scored.sort_by_key(|(s, _)| std::cmp::Reverse(*s));
        scored.into_iter().map(|(_, r)| r).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_context_parses_sse_and_markdown_and_never_auto_executes_shell_send() {
        let att = AttachmentPreview::prepare(
            "kora-shell",
            "curl -H 'Authorization: Bearer secret_token_12345' https://10.0.1.50/api",
            true,
        );
        assert!(att.redacted.count >= 2);
        assert!(!att.redacted.redacted_text.contains("secret_token_12345"));
        assert!(!att.redacted.redacted_text.contains("10.0.1.50"));

        assert_eq!(
            parse_sse_delta(
                ProviderKind::OpenAiCompatible,
                r#"data: {"choices":[{"delta":{"content":"hello "}}]}"#
            ),
            Some("hello ".into())
        );
        assert_eq!(
            parse_sse_delta(
                ProviderKind::Anthropic,
                r#"data: {"delta":{"text":"claude"}}"#
            ),
            Some("claude".into())
        );

        let blocks = parse_markdown_blocks("Run this:\n```bash\njournalctl -xe\n```\nDone.");
        assert_eq!(blocks.len(), 3);
        let safe = sanitize_shell_insert_command("ls -la\nrm -rf /tmp/x\n");
        assert!(!safe.contains('\n'));
        assert!(!safe.contains('\r'));
    }

    #[test]
    fn incognito_and_screencast_safeguard_wipe_memory_and_release_shm() {
        let mut drawer = AiDrawerState::new(true);
        drawer.open();
        assert!(drawer.shm.byte_len() > 0);
        drawer.incognito_messages.push(("secret q".into(), "secret a".into()));

        drawer.on_vault_lock_all();
        assert!(!drawer.visible);
        assert!(drawer.incognito_messages.is_empty());
        assert_eq!(drawer.shm.byte_len(), 0);
    }
}
