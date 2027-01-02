//! Unified pure-Wayland single-line & multi-line text input state machine shared by
//! `KoraLaunch`, `KoraPolkit`, `KoraLock`, `KoraAI`, `KoraBar` search, and `KoraShot` text labels.
//!
//! Features:
//! - Full `zwp_text_input_v3` IME preedit composition state + cursor rectangle reporting
//! - Optional password masking (`•`) backed by `Zeroize` scrubbing on clear/drop
//! - Selection, undo history, word deletion (`Ctrl+W`), line clear (`Ctrl+U`), Home/End (`Ctrl+A/E`)
//! - Unified ecosystem navigation actions (`Esc`, `Ctrl+J`/`Ctrl+K`, `Tab`/`Shift+Tab`, `Enter`)

#![forbid(unsafe_code)]

use zeroize::Zeroize;

/// Unified high-level keyboard navigation/editing command across all Kora popup surfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputAction {
    None,
    Changed,
    Submit,
    Cancel,
    FocusNext,
    FocusPrev,
    SelectNext,
    SelectPrev,
}

/// Logical key event fed into [`TextInput`] from Wayland `wl_keyboard` / `kbvm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyEvent {
    Char(char),
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    Enter,
    Escape,
    Tab,
    BackTab,
    Ctrl(char),
}

/// IME composition state synchronized with `zwp_text_input_v3`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreeditState {
    pub text: String,
    pub cursor_begin: usize,
    pub cursor_end: usize,
}

/// Screen-space cursor rectangle reported to the Wayland compositor via
/// `zwp_text_input_v3.set_cursor_rectangle` so the Fcitx5/IBus candidate popup tracks the caret.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CursorRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Unified text input buffer with IME preedit, password masking, and undo stack.
#[derive(Debug, Clone)]
pub struct TextInput {
    buf: String,
    cursor_byte: usize,
    selection_anchor: Option<usize>,
    preedit: PreeditState,
    password_mode: bool,
    multiline: bool,
    max_chars: usize,
    undo_stack: Vec<(String, usize)>,
}

impl Default for TextInput {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TextInput {
    fn drop(&mut self) {
        if self.password_mode {
            self.scrub();
        }
    }
}

impl TextInput {
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: String::new(),
            cursor_byte: 0,
            selection_anchor: None,
            preedit: PreeditState::default(),
            password_mode: false,
            multiline: false,
            max_chars: 4096,
            undo_stack: Vec::new(),
        }
    }

    #[must_use]
    pub fn password() -> Self {
        let mut s = Self::new();
        s.password_mode = true;
        s.max_chars = 512;
        s
    }

    #[must_use]
    pub fn multiline() -> Self {
        let mut s = Self::new();
        s.multiline = true;
        s.max_chars = 16_384;
        s
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.buf
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty() && self.preedit.text.is_empty()
    }

    #[must_use]
    pub fn cursor_byte(&self) -> usize {
        self.cursor_byte
    }

    #[must_use]
    pub fn preedit(&self) -> &PreeditState {
        &self.preedit
    }

    #[must_use]
    pub fn is_password(&self) -> bool {
        self.password_mode
    }

    /// Render-ready text (masking characters as `•` when `password_mode == true`,
    /// or splicing active IME preedit at the caret position).
    #[must_use]
    pub fn display_text(&self) -> String {
        if self.password_mode {
            return "•".repeat(self.buf.chars().count());
        }
        if self.preedit.text.is_empty() {
            return self.buf.clone();
        }
        let mut out = String::with_capacity(self.buf.len() + self.preedit.text.len());
        out.push_str(&self.buf[..self.cursor_byte]);
        out.push_str(&self.preedit.text);
        out.push_str(&self.buf[self.cursor_byte..]);
        out
    }

    /// Compute the compositor cursor rectangle for `zwp_text_input_v3.set_cursor_rectangle`.
    #[must_use]
    pub fn cursor_rect(&self, origin_x: i32, origin_y: i32, char_width_px: i32, line_h: i32) -> CursorRect {
        let prefix_chars = self.buf[..self.cursor_byte].chars().count()
            + self.preedit.text.chars().count();
        CursorRect {
            x: origin_x + (prefix_chars as i32) * char_width_px.max(1),
            y: origin_y,
            width: 2,
            height: line_h.max(16),
        }
    }

    /// Set or clear IME preedit composition string (from `zwp_text_input_v3::preedit_string`).
    pub fn set_preedit(&mut self, text: String, cursor_begin: usize, cursor_end: usize) {
        if self.password_mode {
            // Password fields never compose IME preedit.
            self.preedit = PreeditState::default();
            return;
        }
        self.preedit = PreeditState {
            text,
            cursor_begin,
            cursor_end,
        };
    }

    /// Commit text from IME (`zwp_text_input_v3::commit_string`) or clipboard paste.
    pub fn commit_str(&mut self, text: &str) -> InputAction {
        self.preedit = PreeditState::default();
        if text.is_empty() {
            return InputAction::None;
        }
        self.push_undo();
        self.delete_selection();
        let mut changed = false;
        for ch in text.chars() {
            if !self.multiline && (ch == '\n' || ch == '\r') {
                continue;
            }
            if self.buf.chars().count() >= self.max_chars {
                break;
            }
            self.buf.insert(self.cursor_byte, ch);
            self.cursor_byte += ch.len_utf8();
            changed = true;
        }
        if changed {
            InputAction::Changed
        } else {
            InputAction::None
        }
    }

    /// Replace full buffer text (e.g. when pre-filling `KoraLaunch` with `@` or `=`).
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.scrub();
        self.buf = text.into();
        self.cursor_byte = self.buf.len();
    }

    /// Securely zeroize the underlying buffer and undo stack.
    pub fn scrub(&mut self) {
        self.buf.zeroize();
        self.buf.clear();
        self.preedit.text.zeroize();
        self.preedit.text.clear();
        for (s, _) in &mut self.undo_stack {
            s.zeroize();
        }
        self.undo_stack.clear();
        self.cursor_byte = 0;
        self.selection_anchor = None;
    }

    /// Handle a logical key event and return the unified ecosystem [`InputAction`].
    pub fn handle_key(&mut self, key: KeyEvent) -> InputAction {
        match key {
            KeyEvent::Escape => InputAction::Cancel,
            KeyEvent::Enter => {
                if self.multiline {
                    self.commit_str("\n")
                } else {
                    InputAction::Submit
                }
            }
            KeyEvent::Tab => InputAction::FocusNext,
            KeyEvent::BackTab => InputAction::FocusPrev,
            KeyEvent::Up => InputAction::SelectPrev,
            KeyEvent::Down => InputAction::SelectNext,
            KeyEvent::Char(ch) => {
                if ch.is_control() {
                    return InputAction::None;
                }
                self.commit_str(&ch.to_string())
            }
            KeyEvent::Backspace => {
                if !self.preedit.text.is_empty() {
                    self.preedit.text.pop();
                    return InputAction::Changed;
                }
                if self.selection_anchor.is_some() {
                    self.push_undo();
                    self.delete_selection();
                    return InputAction::Changed;
                }
                if self.cursor_byte == 0 {
                    return InputAction::None;
                }
                self.push_undo();
                let prev = self.prev_char_boundary(self.cursor_byte);
                self.buf.drain(prev..self.cursor_byte);
                self.cursor_byte = prev;
                InputAction::Changed
            }
            KeyEvent::Delete => {
                if self.selection_anchor.is_some() {
                    self.push_undo();
                    self.delete_selection();
                    return InputAction::Changed;
                }
                if self.cursor_byte >= self.buf.len() {
                    return InputAction::None;
                }
                self.push_undo();
                let next = self.next_char_boundary(self.cursor_byte);
                self.buf.drain(self.cursor_byte..next);
                InputAction::Changed
            }
            KeyEvent::Left => {
                self.selection_anchor = None;
                self.cursor_byte = self.prev_char_boundary(self.cursor_byte);
                InputAction::None
            }
            KeyEvent::Right => {
                self.selection_anchor = None;
                self.cursor_byte = self.next_char_boundary(self.cursor_byte);
                InputAction::None
            }
            KeyEvent::Home => {
                self.selection_anchor = None;
                self.cursor_byte = 0;
                InputAction::None
            }
            KeyEvent::End => {
                self.selection_anchor = None;
                self.cursor_byte = self.buf.len();
                InputAction::None
            }
            KeyEvent::Ctrl(c) => match c.to_ascii_lowercase() {
                'j' | 'n' => InputAction::SelectNext,
                'k' | 'p' => InputAction::SelectPrev,
                'a' => {
                    self.selection_anchor = Some(0);
                    self.cursor_byte = self.buf.len();
                    InputAction::None
                }
                'e' => {
                    self.selection_anchor = None;
                    self.cursor_byte = self.buf.len();
                    InputAction::None
                }
                'u' => {
                    if self.cursor_byte == 0 {
                        return InputAction::None;
                    }
                    self.push_undo();
                    self.buf.drain(0..self.cursor_byte);
                    self.cursor_byte = 0;
                    self.selection_anchor = None;
                    InputAction::Changed
                }
                'w' => {
                    if self.cursor_byte == 0 {
                        return InputAction::None;
                    }
                    self.push_undo();
                    let start = self.prev_word_boundary(self.cursor_byte);
                    self.buf.drain(start..self.cursor_byte);
                    self.cursor_byte = start;
                    self.selection_anchor = None;
                    InputAction::Changed
                }
                'z' => {
                    if let Some((prev_buf, prev_cur)) = self.undo_stack.pop() {
                        self.buf = prev_buf;
                        self.cursor_byte = prev_cur.min(self.buf.len());
                        self.selection_anchor = None;
                        InputAction::Changed
                    } else {
                        InputAction::None
                    }
                }
                _ => InputAction::None,
            },
        }
    }

    fn push_undo(&mut self) {
        if self.password_mode {
            return; // Never retain plaintext password history in undo stack
        }
        if self.undo_stack.len() >= 32 {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push((self.buf.clone(), self.cursor_byte));
    }

    fn delete_selection(&mut self) {
        if let Some(anchor) = self.selection_anchor.take() {
            let (lo, hi) = if anchor <= self.cursor_byte {
                (anchor, self.cursor_byte)
            } else {
                (self.cursor_byte, anchor)
            };
            if lo < hi && hi <= self.buf.len() {
                self.buf.drain(lo..hi);
                self.cursor_byte = lo;
            }
        }
    }

    fn prev_char_boundary(&self, mut idx: usize) -> usize {
        if idx == 0 {
            return 0;
        }
        idx -= 1;
        while idx > 0 && !self.buf.is_char_boundary(idx) {
            idx -= 1;
        }
        idx
    }

    fn next_char_boundary(&self, mut idx: usize) -> usize {
        if idx >= self.buf.len() {
            return self.buf.len();
        }
        idx += 1;
        while idx < self.buf.len() && !self.buf.is_char_boundary(idx) {
            idx += 1;
        }
        idx
    }

    fn prev_word_boundary(&self, idx: usize) -> usize {
        let prefix = &self.buf[..idx];
        let is_delim = |c: char| c.is_whitespace() || matches!(c, '/' | '-' | '_' | '.');
        let trimmed = prefix.trim_end_matches(is_delim);
        if trimmed.is_empty() {
            return 0;
        }
        // Advance by `ch.len_utf8()` (NOT `+ 1`!) so multi-byte Unicode whitespace like `\u{3000}`
        // always lands on a valid UTF-8 character boundary.
        trimmed
            .char_indices()
            .rev()
            .find(|&(_, c)| is_delim(c))
            .map(|(pos, c)| pos + c.len_utf8())
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_unicode_editing_ime_preedit_and_ctrl_shortcuts() {
        let mut inp = TextInput::new();
        assert_eq!(inp.commit_str("hello 世界"), InputAction::Changed);
        inp.set_preedit("zhong".into(), 0, 5);
        assert_eq!(inp.display_text(), "hello 世界zhong");
        assert_eq!(inp.commit_str("中"), InputAction::Changed);
        assert_eq!(inp.text(), "hello 世界中");

        // Ctrl+W removes last word; Ctrl+Z undoes word deletion
        assert_eq!(inp.handle_key(KeyEvent::Ctrl('w')), InputAction::Changed);
        assert_eq!(inp.text(), "hello ");
        assert_eq!(inp.handle_key(KeyEvent::Ctrl('z')), InputAction::Changed);
        assert_eq!(inp.text(), "hello 世界中");

        // Multi-byte CJK fullwidth space `\u{3000}` and trailing `/` never panic or stall Ctrl+W
        inp.set_text("甲\u{3000}乙丙/");
        assert_eq!(inp.handle_key(KeyEvent::Ctrl('w')), InputAction::Changed);
        assert_eq!(inp.text(), "甲\u{3000}");

        // Unified navigation
        assert_eq!(inp.handle_key(KeyEvent::Ctrl('j')), InputAction::SelectNext);
        assert_eq!(inp.handle_key(KeyEvent::Ctrl('k')), InputAction::SelectPrev);
        assert_eq!(inp.handle_key(KeyEvent::Escape), InputAction::Cancel);
    }

    #[test]
    fn password_mode_masks_output_and_skips_undo_history() {
        let mut pwd = TextInput::password();
        pwd.commit_str("s3cr3t!");
        assert_eq!(pwd.display_text(), "•••••••");
        pwd.set_preedit("abc".into(), 0, 3);
        assert!(pwd.preedit().text.is_empty());
        pwd.scrub();
        assert!(pwd.is_empty());
    }
}
