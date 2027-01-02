//! Fast-path VT100/xterm/OSC/Kitty state machine with ASCII span scanning,
//! `OSC 7`, `OSC 133`, `OSC 9;4`, `DECSET 2026`, write-only `OSC 52`, and query-spoofing guard.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::cell::{Cell, CellFlags};
use crate::page::{CommandBlock, LineRow, ScrollbackPool};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressUpdateEvent {
    pub state: u8,
    pub percent: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyGraphicsEvent {
    pub params: String,
    pub payload_len: usize,
}

/// High-level semantic events emitted by the VT parser for `KoraShell` & `KoraBar`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VtEvent {
    Bell,
    TitleChanged(String),
    CwdChanged(String),
    Progress(ProgressUpdateEvent),
    ClipboardWriteBase64(String),
    CommandFinished(CommandBlock),
    KittyGraphics(KittyGraphicsEvent),
    SpoofingBlocked(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseState {
    Ground,
    Escape,
    Csi,
    Osc,
    Apc,
    OscEsc,
    ApcEsc,
}

/// Complete live terminal screen & VT state machine for one pane.
#[derive(Debug)]
pub struct TerminalState {
    cols: usize,
    rows: usize,
    grid: Vec<LineRow>,
    alt_grid: Option<Vec<LineRow>>,
    scrollback: ScrollbackPool,
    cursor_x: usize,
    cursor_y: usize,
    saved_cursor: (usize, usize),
    scroll_top: usize,
    scroll_bottom: usize,
    fg: u32,
    bg: u32,
    flags: CellFlags,
    synchronized_output: bool,
    title: String,
    cwd: String,
    state: ParseState,
    buf: Vec<u8>,
    utf8_pending: Vec<u8>,
    blocks: Vec<CommandBlock>,
    active_block: Option<CommandBlock>,
    next_block_id: u64,
    events: Vec<VtEvent>,
}

impl TerminalState {
    #[must_use]
    pub fn new(cols: usize, rows: usize, scrollback_lines: usize) -> Self {
        let cols = cols.max(2);
        let rows = rows.max(2);
        Self {
            cols,
            rows,
            grid: (0..rows).map(|_| LineRow::new(cols)).collect(),
            alt_grid: None,
            scrollback: ScrollbackPool::new(scrollback_lines),
            cursor_x: 0,
            cursor_y: 0,
            saved_cursor: (0, 0),
            scroll_top: 0,
            scroll_bottom: rows - 1,
            fg: 0,
            bg: 0,
            flags: CellFlags::empty(),
            synchronized_output: false,
            title: String::new(),
            cwd: String::new(),
            state: ParseState::Ground,
            buf: Vec::with_capacity(256),
            utf8_pending: Vec::with_capacity(4),
            blocks: Vec::new(),
            active_block: None,
            next_block_id: 1,
            events: Vec::new(),
        }
    }

    #[must_use]
    pub const fn cols(&self) -> usize {
        self.cols
    }

    #[must_use]
    pub const fn rows(&self) -> usize {
        self.rows
    }

    #[must_use]
    pub const fn cursor(&self) -> (usize, usize) {
        (self.cursor_x, self.cursor_y)
    }

    #[must_use]
    pub const fn is_synchronized_output(&self) -> bool {
        self.synchronized_output
    }

    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    #[must_use]
    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    #[must_use]
    pub fn grid(&self) -> &[LineRow] {
        &self.grid
    }

    #[must_use]
    pub fn scrollback(&self) -> &ScrollbackPool {
        &self.scrollback
    }

    pub fn scrollback_mut(&mut self) -> &mut ScrollbackPool {
        &mut self.scrollback
    }

    #[must_use]
    pub fn command_blocks(&self) -> &[CommandBlock] {
        &self.blocks
    }

    /// Return the most recent failed `OSC 133` command block (`exit_code != 0`).
    #[must_use]
    pub fn last_failed_block(&self) -> Option<&CommandBlock> {
        self.blocks
            .iter()
            .rev()
            .find(|b| b.exit_code.is_some_and(|c| c != 0))
    }

    /// Return the text currently visible on the active cursor line (used by `KoraShell`'s
    /// Prod destructive-command soft guard so local edits & pasted commands are both checked!).
    #[must_use]
    pub fn current_cursor_line(&self) -> String {
        self.grid
            .get(self.cursor_y)
            .map(LineRow::to_trimmed_string)
            .unwrap_or_default()
    }

    pub fn drain_events(&mut self) -> Vec<VtEvent> {
        std::mem::take(&mut self.events)
    }

    fn push_event(&mut self, ev: VtEvent) {
        if self.events.len() >= 256 {
            self.events.remove(0);
        }
        self.events.push(ev);
    }

    /// Resize active viewport and synchronously reflow hot scrollback rows.
    pub fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let cols = new_cols.max(2);
        let rows = new_rows.max(2);
        for row in &mut self.grid {
            row.cells.resize(cols, Cell::BLANK);
        }
        while self.grid.len() < rows {
            self.grid.push(LineRow::new(cols));
        }
        while self.grid.len() > rows {
            if self.alt_grid.is_none() {
                let evicted = self.grid.remove(0);
                self.scrollback.push_line(evicted);
            } else {
                self.grid.pop();
            }
        }
        self.cols = cols;
        self.rows = rows;
        self.scroll_top = 0;
        self.scroll_bottom = rows - 1;
        self.cursor_x = self.cursor_x.min(cols - 1);
        self.cursor_y = self.cursor_y.min(rows - 1);
        self.scrollback.reflow_hot(cols);
    }

    /// Feed raw PTY / SSH byte stream through the ASCII ground fast-path and VT state machine.
    pub fn feed_bytes(&mut self, input: &[u8]) {
        let mut i = 0;
        while i < input.len() {
            if self.state == ParseState::Ground && self.utf8_pending.is_empty() {
                // Fast-path: scan contiguous printable ASCII span (`0x20..=0x7E`)
                let start = i;
                while i < input.len() && input[i] >= 0x20 && input[i] <= 0x7E {
                    i += 1;
                }
                if i > start {
                    self.put_ascii_slice(&input[start..i]);
                    continue;
                }
            }

            let b = input[i];
            i += 1;
            self.process_byte(b);
        }
    }

    fn put_ascii_slice(&mut self, slice: &[u8]) {
        for &b in slice {
            self.put_char(b as char);
        }
    }

    fn process_byte(&mut self, b: u8) {
        match self.state {
            ParseState::Ground => {
                if !self.utf8_pending.is_empty() {
                    if (b & 0xC0) == 0x80 && self.utf8_pending.len() < 4 {
                        self.utf8_pending.push(b);
                        let decoded = std::str::from_utf8(&self.utf8_pending)
                            .ok()
                            .map(String::from);
                        if let Some(s) = decoded {
                            self.utf8_pending.clear();
                            for ch in s.chars() {
                                self.put_char(ch);
                            }
                        }
                        return;
                    }
                    self.utf8_pending.clear();
                }

                match b {
                    0x1B => {
                        self.state = ParseState::Escape;
                        self.buf.clear();
                    }
                    0x07 => self.push_event(VtEvent::Bell),
                    0x08 => self.cursor_x = self.cursor_x.saturating_sub(1),
                    0x09 => {
                        let next_tab = ((self.cursor_x / 8) + 1) * 8;
                        self.cursor_x = next_tab.min(self.cols - 1);
                    }
                    0x0A..=0x0C => self.line_feed(),
                    0x0D => self.cursor_x = 0,
                    0x20..=0x7E => self.put_char(b as char),
                    0xC0..=0xF7 => {
                        self.utf8_pending.clear();
                        self.utf8_pending.push(b);
                    }
                    _ => {}
                }
            }
            ParseState::Escape => match b {
                b'[' => {
                    self.state = ParseState::Csi;
                    self.buf.clear();
                }
                b']' => {
                    self.state = ParseState::Osc;
                    self.buf.clear();
                }
                b'_' => {
                    self.state = ParseState::Apc;
                    self.buf.clear();
                }
                b'7' => {
                    self.saved_cursor = (self.cursor_x, self.cursor_y);
                    self.state = ParseState::Ground;
                }
                b'8' => {
                    self.cursor_x = self.saved_cursor.0.min(self.cols - 1);
                    self.cursor_y = self.saved_cursor.1.min(self.rows - 1);
                    self.state = ParseState::Ground;
                }
                b'M' => {
                    if self.cursor_y == self.scroll_top {
                        self.scroll_down(1);
                    } else {
                        self.cursor_y = self.cursor_y.saturating_sub(1);
                    }
                    self.state = ParseState::Ground;
                }
                _ => self.state = ParseState::Ground,
            },
            ParseState::Csi => {
                if (0x40..=0x7E).contains(&b) {
                    let params = String::from_utf8_lossy(&self.buf).into_owned();
                    self.handle_csi(&params, b as char);
                    self.buf.clear();
                    self.state = ParseState::Ground;
                } else if self.buf.len() < 128 {
                    self.buf.push(b);
                } else {
                    self.buf.clear();
                    self.state = ParseState::Ground;
                }
            }
            ParseState::Osc => match b {
                0x07 => {
                    let payload = String::from_utf8_lossy(&self.buf).into_owned();
                    self.handle_osc(&payload);
                    self.buf.clear();
                    self.state = ParseState::Ground;
                }
                0x1B => self.state = ParseState::OscEsc,
                _ => {
                    if self.buf.len() < 64 * 1024 {
                        self.buf.push(b);
                    }
                }
            },
            ParseState::OscEsc => {
                if b == b'\\' {
                    let payload = String::from_utf8_lossy(&self.buf).into_owned();
                    self.handle_osc(&payload);
                }
                self.buf.clear();
                self.state = ParseState::Ground;
            }
            ParseState::Apc => match b {
                0x1B => self.state = ParseState::ApcEsc,
                _ => {
                    if self.buf.len() < 128 * 1024 {
                        self.buf.push(b);
                    }
                }
            },
            ParseState::ApcEsc => {
                if b == b'\\' {
                    self.handle_apc();
                }
                self.buf.clear();
                self.state = ParseState::Ground;
            }
        }
    }

    fn put_char(&mut self, ch: char) {
        if self.cursor_x >= self.cols {
            if let Some(row) = self.grid.get_mut(self.cursor_y) {
                row.wrapped = true;
            }
            self.cursor_x = 0;
            self.line_feed();
        }
        if let Some(row) = self.grid.get_mut(self.cursor_y) {
            if let Some(cell) = row.cells.get_mut(self.cursor_x) {
                cell.ch = ch as u32;
                cell.fg = self.fg;
                cell.bg = self.bg;
                cell.flags = self.flags.bits();
                cell.extra_idx = 0;
            }
        }
        self.cursor_x += 1;
    }

    fn line_feed(&mut self) {
        if let Some(block) = &mut self.active_block {
            if block.output_preview.len() < 256 {
                let line = self.grid[self.cursor_y].to_trimmed_string();
                if !line.is_empty() {
                    block.output_preview.push(line);
                }
            }
        }
        if self.cursor_y >= self.scroll_bottom {
            self.scroll_up(1);
        } else {
            self.cursor_y = (self.cursor_y + 1).min(self.rows - 1);
        }
    }

    fn scroll_up(&mut self, n: usize) {
        for _ in 0..n.min(self.rows) {
            let evicted = self.grid.remove(self.scroll_top);
            if self.scroll_top == 0 && self.alt_grid.is_none() {
                self.scrollback.push_line(evicted);
            }
            self.grid.insert(self.scroll_bottom, LineRow::new(self.cols));
        }
    }

    fn scroll_down(&mut self, n: usize) {
        for _ in 0..n.min(self.rows) {
            self.grid.remove(self.scroll_bottom);
            self.grid.insert(self.scroll_top, LineRow::new(self.cols));
        }
    }

    fn handle_csi(&mut self, raw_params: &str, final_ch: char) {
        let private = raw_params.starts_with('?');
        let cleaned = raw_params.trim_start_matches(['?', '>', '!']);
        let params: Vec<usize> = if cleaned.is_empty() {
            Vec::new()
        } else {
            cleaned
                .split(';')
                .map(|p| p.parse::<usize>().unwrap_or(0))
                .collect()
        };
        let p1 = params.first().copied().unwrap_or(0);
        let p2 = params.get(1).copied().unwrap_or(0);

        // Terminal Query Spoofing Guard: strictly block CSI 21 t (title exfiltration)
        if final_ch == 't' && p1 == 21 {
            self.events
                .push(VtEvent::SpoofingBlocked("CSI 21 t title query blocked".into()));
            return;
        }

        if private {
            match (p1, final_ch) {
                (2026, 'h') => self.synchronized_output = true,
                (2026, 'l') => self.synchronized_output = false,
                (1049, 'h') if self.alt_grid.is_none() => {
                    let main = std::mem::replace(
                        &mut self.grid,
                        (0..self.rows).map(|_| LineRow::new(self.cols)).collect(),
                    );
                    self.alt_grid = Some(main);
                    self.cursor_x = 0;
                    self.cursor_y = 0;
                }
                (1049, 'l') => {
                    if let Some(main) = self.alt_grid.take() {
                        self.grid = main;
                    }
                }
                _ => {}
            }
            return;
        }

        match final_ch {
            'A' => self.cursor_y = self.cursor_y.saturating_sub(p1.max(1)),
            'B' => self.cursor_y = (self.cursor_y + p1.max(1)).min(self.rows - 1),
            'C' => self.cursor_x = (self.cursor_x + p1.max(1)).min(self.cols - 1),
            'D' => self.cursor_x = self.cursor_x.saturating_sub(p1.max(1)),
            'H' | 'f' => {
                self.cursor_y = p1.saturating_sub(1).min(self.rows - 1);
                self.cursor_x = p2.saturating_sub(1).min(self.cols - 1);
            }
            'J' => match p1 {
                2 | 3 => {
                    for row in &mut self.grid {
                        row.cells.fill(Cell::BLANK);
                    }
                }
                0 => {
                    if let Some(row) = self.grid.get_mut(self.cursor_y) {
                        for c in &mut row.cells[self.cursor_x.min(self.cols)..] {
                            *c = Cell::BLANK;
                        }
                    }
                    for row in &mut self.grid[(self.cursor_y + 1)..] {
                        row.cells.fill(Cell::BLANK);
                    }
                }
                _ => {}
            },
            'K' => {
                if let Some(row) = self.grid.get_mut(self.cursor_y) {
                    match p1 {
                        0 => {
                            for c in &mut row.cells[self.cursor_x.min(self.cols)..] {
                                *c = Cell::BLANK;
                            }
                        }
                        1 => {
                            let end = (self.cursor_x + 1).min(self.cols);
                            for c in &mut row.cells[..end] {
                                *c = Cell::BLANK;
                            }
                        }
                        2 => row.cells.fill(Cell::BLANK),
                        _ => {}
                    }
                }
            }
            'r' => {
                let top = p1.saturating_sub(1).min(self.rows - 1);
                let bot = if p2 == 0 {
                    self.rows - 1
                } else {
                    p2.saturating_sub(1).min(self.rows - 1)
                };
                if top < bot {
                    self.scroll_top = top;
                    self.scroll_bottom = bot;
                }
            }
            'm' => self.handle_sgr(&params),
            _ => {}
        }
    }

    fn handle_sgr(&mut self, params: &[usize]) {
        if params.is_empty() {
            self.reset_sgr();
            return;
        }
        let mut idx = 0;
        while idx < params.len() {
            match params[idx] {
                0 => self.reset_sgr(),
                1 => self.flags.insert(CellFlags::BOLD),
                2 => self.flags.insert(CellFlags::DIM),
                3 => self.flags.insert(CellFlags::ITALIC),
                4 => self.flags.insert(CellFlags::UNDERLINE),
                7 => self.flags.insert(CellFlags::INVERSE),
                9 => self.flags.insert(CellFlags::STRIKE),
                22 => self.flags.remove(CellFlags::BOLD | CellFlags::DIM),
                23 => self.flags.remove(CellFlags::ITALIC),
                24 => self.flags.remove(CellFlags::UNDERLINE),
                27 => self.flags.remove(CellFlags::INVERSE),
                30..=37 => self.fg = ansi16_color(params[idx] - 30),
                38 if params.get(idx + 1) == Some(&2) && idx + 4 < params.len() => {
                    self.fg = pack_rgb(params[idx + 2], params[idx + 3], params[idx + 4]);
                    idx += 4;
                }
                39 => self.fg = 0,
                40..=47 => self.bg = ansi16_color(params[idx] - 40),
                48 if params.get(idx + 1) == Some(&2) && idx + 4 < params.len() => {
                    self.bg = pack_rgb(params[idx + 2], params[idx + 3], params[idx + 4]);
                    idx += 4;
                }
                49 => self.bg = 0,
                90..=97 => self.fg = ansi16_color(params[idx] - 90 + 8),
                100..=107 => self.bg = ansi16_color(params[idx] - 100 + 8),
                _ => {}
            }
            idx += 1;
        }
    }

    fn reset_sgr(&mut self) {
        self.fg = 0;
        self.bg = 0;
        self.flags = CellFlags::empty();
    }

    fn handle_osc(&mut self, payload: &str) {
        let Some((code, rest)) = payload.split_once(';') else {
            return;
        };
        match code {
            "0" | "2" => {
                self.title = rest.to_string();
                self.push_event(VtEvent::TitleChanged(self.title.clone()));
            }
            "7" => {
                let path = rest
                    .strip_prefix("file://")
                    .and_then(|s| s.find('/').map(|idx| &s[idx..]))
                    .unwrap_or(rest);
                self.cwd = path.to_string();
                self.push_event(VtEvent::CwdChanged(self.cwd.clone()));
            }
            "9" => {
                // OSC 9;4;<state>;<percent>
                let parts: Vec<&str> = rest.split(';').collect();
                if parts.first() == Some(&"4") {
                    let st = parts.get(1).and_then(|s| s.parse::<u8>().ok()).unwrap_or(0);
                    let pct = parts
                        .get(2)
                        .and_then(|s| s.parse::<u8>().ok())
                        .unwrap_or(0)
                        .min(100);
                    self.events
                        .push(VtEvent::Progress(ProgressUpdateEvent { state: st, percent: pct }));
                }
            }
            "52" => {
                // Strict write-only OSC 52: NEVER answer `?` clipboard read queries!
                if let Some((_sel, data)) = rest.split_once(';') {
                    if data.trim() == "?" {
                        self.push_event(VtEvent::SpoofingBlocked(
                            "OSC 52 clipboard read query blocked".into(),
                        ));
                    } else if !data.is_empty() && data.len() <= 64 * 1024 {
                        self.events
                            .push(VtEvent::ClipboardWriteBase64(data.to_string()));
                    }
                }
            }
            "133" => self.handle_osc_133(rest),
            _ => {}
        }
    }

    fn handle_osc_133(&mut self, rest: &str) {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let mut parts = rest.split(';');
        match parts.next().unwrap_or("") {
            "A" => {
                // Prompt start
            }
            "B" => {
                // Command input start
                let id = self.next_block_id;
                self.next_block_id += 1;
                self.active_block = Some(CommandBlock {
                    id,
                    cwd: self.cwd.clone(),
                    command: String::new(),
                    exit_code: None,
                    output_preview: Vec::new(),
                    started_unix_ms: now_ms,
                    duration_ms: 0,
                });
            }
            "C" => {
                // Execution started — capture command text from cursor line
                let cmd_line = self.current_cursor_line();
                if let Some(block) = &mut self.active_block {
                    block.command = cmd_line;
                }
            }
            "D" => {
                let exit_code = parts.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
                if let Some(mut block) = self.active_block.take() {
                    block.exit_code = Some(exit_code);
                    block.duration_ms = now_ms.saturating_sub(block.started_unix_ms);
                    if self.blocks.len() >= 128 {
                        self.blocks.remove(0);
                    }
                    self.blocks.push(block.clone());
                    self.push_event(VtEvent::CommandFinished(block));
                }
            }
            _ => {}
        }
    }

    fn handle_apc(&mut self) {
        if self.buf.first() == Some(&b'G') {
            let body = &self.buf[1..];
            let (params, payload_len) = match body.iter().position(|&b| b == b';') {
                Some(idx) => (
                    String::from_utf8_lossy(&body[..idx]).into_owned(),
                    body.len().saturating_sub(idx + 1),
                ),
                None => (String::from_utf8_lossy(body).into_owned(), 0),
            };
            self.push_event(VtEvent::KittyGraphics(KittyGraphicsEvent {
                params,
                payload_len,
            }));
        }
    }
}

fn pack_rgb(r: usize, g: usize, b: usize) -> u32 {
    0xFF00_0000 | (((r.min(255) as u32) << 16) | ((g.min(255) as u32) << 8) | (b.min(255) as u32))
}

fn ansi16_color(idx: usize) -> u32 {
    const TABLE: [u32; 16] = [
        0xFF1E293B, 0xFFEF4444, 0xFF22C55E, 0xFFEAB308, 0xFF3B82F6, 0xFFA855F7, 0xFF06B6D4,
        0xFFE2E8F0, 0xFF64748B, 0xFFF87171, 0xFF4ADE80, 0xFFFACC15, 0xFF60A5FA, 0xFFC084FC,
        0xFF22D3EE, 0xFFF8FAFC,
    ];
    TABLE[idx.min(15)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc_133_osc_9_4_and_spoofing_guards_work() {
        let mut vt = TerminalState::new(80, 24, 1000);
        vt.feed_bytes(b"\x1b]7;file://host/srv/app\x07");
        vt.feed_bytes(b"\x1b]133;B\x07cargo test\x1b]133;C\x07\r\nfailed line\r\n\x1b]133;D;101\x07");
        vt.feed_bytes(b"\x1b]9;4;1;75\x07");
        vt.feed_bytes(b"\x1b[21t");
        vt.feed_bytes(b"\x1b]52;c;?\x07");

        assert_eq!(vt.cwd(), "/srv/app");
        let failed = vt.last_failed_block().unwrap();
        assert_eq!(failed.exit_code, Some(101));
        assert!(failed.command.contains("cargo test"));

        let events = vt.drain_events();
        assert!(events
            .iter()
            .any(|e| matches!(e, VtEvent::Progress(ProgressUpdateEvent { state: 1, percent: 75 }))));
        let blocked_count = events
            .iter()
            .filter(|e| matches!(e, VtEvent::SpoofingBlocked(_)))
            .count();
        assert_eq!(blocked_count, 2);
    }

    #[test]
    fn fuzz_10mb_malformed_stream_never_panics_and_compresses_cold_scrollback() {
        let mut vt = TerminalState::new(80, 24, 2000);
        let pattern = b"\x1b[38;2;255;0;128mhello world\x1b[999;999H\x1b]999;garbage\x07\x1b_Ga=T,f=32;AAAA\x1b\\\r\n";
        let repeat = (10 * 1024 * 1024) / pattern.len();
        let mut chunk = Vec::with_capacity(pattern.len() * 128);
        for _ in 0..128 {
            chunk.extend_from_slice(pattern);
        }
        for _ in 0..(repeat / 128).max(1) {
            vt.feed_bytes(&chunk);
            vt.drain_events();
        }
        assert!(vt.scrollback().total_lines() <= 2000);
        vt.scrollback_mut().force_hibernate();
        assert!(vt.scrollback().cold_compressed_bytes() > 0);
        assert!(!vt.scrollback().tail_text(5).is_empty());
    }
}
