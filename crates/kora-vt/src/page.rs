//! Hot/cold scrollback storage with `lz4_flex` compression, threshold hibernation
//! (`>= 128 KiB` + 60s silent), and `OSC 133` semantic command block tracking.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::cell::Cell;

/// Hibernate cold scrollback pages only once uncompressed buffer exceeds `128 KiB`
/// and the pane has been silent for at least 60 seconds.
pub const HIBERNATE_THRESHOLD_BYTES: usize = 128 * 1024;
pub const HIBERNATE_SILENCE_SECS: u64 = 60;
pub const COLD_CHUNK_LINES: usize = 128;

/// Semantic shell command block captured via `OSC 133` (`A`/`B`/`C`/`D`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandBlock {
    pub id: u64,
    pub cwd: String,
    pub command: String,
    pub exit_code: Option<i32>,
    pub output_preview: Vec<String>,
    pub started_unix_ms: u64,
    pub duration_ms: u64,
}

#[derive(Debug, Clone)]
pub struct LineRow {
    pub cells: Vec<Cell>,
    pub wrapped: bool,
}

impl LineRow {
    #[must_use]
    pub fn new(cols: usize) -> Self {
        Self {
            cells: vec![Cell::BLANK; cols.max(1)],
            wrapped: false,
        }
    }

    #[must_use]
    pub fn to_trimmed_string(&self) -> String {
        let mut s: String = self.cells.iter().map(|c| c.as_char()).collect();
        let trimmed_len = s.trim_end().len();
        s.truncate(trimmed_len);
        s
    }
}

/// Bounded scrollback pool combining uncompressed hot lines with `lz4_flex`-compressed cold chunks.
#[derive(Debug)]
pub struct ScrollbackPool {
    max_lines: usize,
    hot_lines: VecDeque<LineRow>,
    cold_chunks: VecDeque<(usize, Vec<u8>)>,
    last_activity: Instant,
    hibernated: bool,
}

impl ScrollbackPool {
    #[must_use]
    pub fn new(max_lines: usize) -> Self {
        Self {
            max_lines: max_lines.max(256),
            hot_lines: VecDeque::new(),
            cold_chunks: VecDeque::new(),
            last_activity: Instant::now(),
            hibernated: false,
        }
    }

    pub fn push_line(&mut self, row: LineRow) {
        self.last_activity = Instant::now();
        self.hibernated = false;
        self.hot_lines.push_back(row);

        // Compress older chunks once hot buffer grows large
        if self.hot_lines.len() >= COLD_CHUNK_LINES * 3 {
            self.compress_oldest_chunk();
        }
        self.enforce_limit();
    }

    #[must_use]
    pub fn total_lines(&self) -> usize {
        let cold: usize = self.cold_chunks.iter().map(|(n, _)| *n).sum();
        cold + self.hot_lines.len()
    }

    #[must_use]
    pub fn hot_bytes_estimate(&self) -> usize {
        self.hot_lines
            .iter()
            .map(|r| r.cells.len() * std::mem::size_of::<Cell>())
            .sum()
    }

    #[must_use]
    pub fn cold_compressed_bytes(&self) -> usize {
        self.cold_chunks.iter().map(|(_, b)| b.len()).sum()
    }

    /// Compress all hot lines into `lz4_flex` cold chunks if the pane is silent for
    /// `>= 60s` and exceeds the `128 KiB` hibernation threshold.
    pub fn maybe_hibernate(&mut self, now: Instant) -> bool {
        if self.hibernated {
            return false;
        }
        if now.duration_since(self.last_activity) < Duration::from_secs(HIBERNATE_SILENCE_SECS) {
            return false;
        }
        if self.hot_bytes_estimate() < HIBERNATE_THRESHOLD_BYTES {
            return false;
        }
        self.force_hibernate();
        true
    }

    /// Immediately compress all hot scrollback lines into `lz4_flex` chunks.
    pub fn force_hibernate(&mut self) {
        while !self.hot_lines.is_empty() {
            self.compress_oldest_chunk();
        }
        self.hot_lines.shrink_to_fit();
        self.hibernated = true;
    }

    /// Lazily decompress and return the last `count` scrollback lines as UTF-8 text.
    #[must_use]
    pub fn tail_text(&self, count: usize) -> Vec<String> {
        let mut out = Vec::new();
        for row in self.hot_lines.iter().rev().take(count) {
            out.push(row.to_trimmed_string());
        }
        if out.len() < count {
            for (_, blob) in self.cold_chunks.iter().rev() {
                if out.len() >= count {
                    break;
                }
                if let Ok(raw) = lz4_flex::decompress_size_prepended(blob) {
                    let text = String::from_utf8_lossy(&raw);
                    for line in text.lines().rev() {
                        if out.len() >= count {
                            break;
                        }
                        out.push(line.to_string());
                    }
                }
            }
        }
        out.reverse();
        out
    }

    /// Synchronous reflow of uncompressed hot scrollback lines to a new column width
    /// (cold chunks remain compressed and are reflowed lazily on demand).
    pub fn reflow_hot(&mut self, new_cols: usize) {
        let cols = new_cols.max(1);
        for row in &mut self.hot_lines {
            row.cells.resize(cols, Cell::BLANK);
        }
    }

    fn compress_oldest_chunk(&mut self) {
        let take = self.hot_lines.len().min(COLD_CHUNK_LINES);
        if take == 0 {
            return;
        }
        let mut joined = String::with_capacity(take * 80);
        for _ in 0..take {
            if let Some(row) = self.hot_lines.pop_front() {
                joined.push_str(&row.to_trimmed_string());
                joined.push('\n');
            }
        }
        let compressed = lz4_flex::compress_prepend_size(joined.as_bytes());
        self.cold_chunks.push_back((take, compressed));
    }

    fn enforce_limit(&mut self) {
        while self.total_lines() > self.max_lines {
            if self.cold_chunks.pop_front().is_none() {
                self.hot_lines.pop_front();
            }
        }
    }
}
