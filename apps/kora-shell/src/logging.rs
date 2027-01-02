//! Streaming `.log` (plain text) and `.cast` (asciinema v2) Session Logger with
//! mandatory `kora-redact` secret scrubbing before any byte hits disk.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Instant;

use anyhow::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    PlainText,
    AsciicastV2,
}

pub struct SessionLogger {
    format: LogFormat,
    writer: BufWriter<File>,
    started: Instant,
    redact_secrets: bool,
}

impl SessionLogger {
    pub fn open(
        path: &Path,
        format: LogFormat,
        cols: usize,
        rows: usize,
        redact_secrets: bool,
    ) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        let mut writer = BufWriter::new(file);
        if format == LogFormat::AsciicastV2 {
            let header = serde_json::json!({
                "version": 2,
                "width": cols,
                "height": rows,
                "title": "KoraShell Session",
            });
            writeln!(writer, "{header}")?;
        }
        Ok(Self {
            format,
            writer,
            started: Instant::now(),
            redact_secrets,
        })
    }

    pub fn write_chunk(&mut self, raw_text: &str) -> Result<()> {
        let text = if self.redact_secrets {
            kora_redact::redact(raw_text, true).redacted_text
        } else {
            raw_text.to_string()
        };
        match self.format {
            LogFormat::PlainText => {
                self.writer.write_all(text.as_bytes())?;
            }
            LogFormat::AsciicastV2 => {
                let elapsed = self.started.elapsed().as_secs_f64();
                let line = serde_json::json!([elapsed, "o", text]);
                writeln!(self.writer, "{line}")?;
            }
        }
        self.writer.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asciicast_logger_redacts_secrets_before_disk_write() {
        let dir = tempfile::tempdir().unwrap();
        let cast = dir.path().join("demo.cast");
        let mut log = SessionLogger::open(&cast, LogFormat::AsciicastV2, 80, 24, true).unwrap();
        log.write_chunk("export GITHUB_TOKEN=ghp_1234567890abcdef1234567890abcdef1234\n")
            .unwrap();
        let content = std::fs::read_to_string(&cast).unwrap();
        assert!(content.contains("\"version\":2"));
        assert!(!content.contains("ghp_1234567890"));
        assert!(content.contains("[REDACTED"));
    }
}
