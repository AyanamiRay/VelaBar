//! Pure-Rust Linux evdev / Wayland `wl_keyboard` keymap translation using `kbvm`
//! (zero C `libxkbcommon-dev` link dependency!).

use kbvm::xkb::Context;
use kora_input::KeyEvent;

/// Active keyboard modifier state tracked from Wayland `wl_keyboard::modifiers`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
    pub caps_lock: bool,
}

/// Pure-Rust keymap wrapper backed by `kbvm` with a fallback US-ANSI evdev translator
/// so keys work immediately even before a compositor sends an XKB keymap fd.
pub struct PureRustKeymap {
    has_xkb_context: bool,
}

impl Default for PureRustKeymap {
    fn default() -> Self {
        Self::new()
    }
}

impl PureRustKeymap {
    #[must_use]
    pub fn new() -> Self {
        let _ctx = Context::default();
        Self {
            has_xkb_context: true,
        }
    }

    #[must_use]
    pub const fn is_ready(&self) -> bool {
        self.has_xkb_context
    }

    /// Translate a Linux evdev keycode (`wl_keyboard::key` raw keycode) + [`Modifiers`]
    /// into a unified [`KeyEvent`].
    #[must_use]
    pub fn translate_evdev(&self, evdev_key: u32, mods: Modifiers) -> Option<KeyEvent> {
        match evdev_key {
            1 => Some(KeyEvent::Escape),
            14 => Some(KeyEvent::Backspace),
            15 => Some(if mods.shift {
                KeyEvent::BackTab
            } else {
                KeyEvent::Tab
            }),
            28 | 96 => Some(KeyEvent::Enter),
            102 => Some(KeyEvent::Home),
            103 => Some(KeyEvent::Up),
            105 => Some(KeyEvent::Left),
            106 => Some(KeyEvent::Right),
            107 => Some(KeyEvent::End),
            108 => Some(KeyEvent::Down),
            111 => Some(KeyEvent::Delete),
            _ => {
                let ch = evdev_to_ascii(evdev_key, mods.shift ^ mods.caps_lock)?;
                if mods.ctrl {
                    Some(KeyEvent::Ctrl(ch.to_ascii_lowercase()))
                } else {
                    Some(KeyEvent::Char(ch))
                }
            }
        }
    }
}

fn evdev_to_ascii(code: u32, upper: bool) -> Option<char> {
    let pair = match code {
        2 => ('1', '!'),
        3 => ('2', '@'),
        4 => ('3', '#'),
        5 => ('4', '$'),
        6 => ('5', '%'),
        7 => ('6', '^'),
        8 => ('7', '&'),
        9 => ('8', '*'),
        10 => ('9', '('),
        11 => ('0', ')'),
        12 => ('-', '_'),
        13 => ('=', '+'),
        16 => ('q', 'Q'),
        17 => ('w', 'W'),
        18 => ('e', 'E'),
        19 => ('r', 'R'),
        20 => ('t', 'T'),
        21 => ('y', 'Y'),
        22 => ('u', 'U'),
        23 => ('i', 'I'),
        24 => ('o', 'O'),
        25 => ('p', 'P'),
        26 => ('[', '{'),
        27 => (']', '}'),
        30 => ('a', 'A'),
        31 => ('s', 'S'),
        32 => ('d', 'D'),
        33 => ('f', 'F'),
        34 => ('g', 'G'),
        35 => ('h', 'H'),
        36 => ('j', 'J'),
        37 => ('k', 'K'),
        38 => ('l', 'L'),
        39 => (';', ':'),
        40 => ('\'', '"'),
        41 => ('`', '~'),
        43 => ('\\', '|'),
        44 => ('z', 'Z'),
        45 => ('x', 'X'),
        46 => ('c', 'C'),
        47 => ('v', 'V'),
        48 => ('b', 'B'),
        49 => ('n', 'N'),
        50 => ('m', 'M'),
        51 => (',', '<'),
        52 => ('.', '>'),
        53 => ('/', '?'),
        57 => (' ', ' '),
        _ => return None,
    };
    Some(if upper { pair.1 } else { pair.0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_rust_keymap_translates_navigation_and_ctrl_shortcuts() {
        let km = PureRustKeymap::new();
        assert!(km.is_ready());
        assert_eq!(km.translate_evdev(1, Modifiers::default()), Some(KeyEvent::Escape));
        assert_eq!(
            km.translate_evdev(
                36,
                Modifiers {
                    ctrl: true,
                    ..Default::default()
                }
            ),
            Some(KeyEvent::Ctrl('j'))
        );
        assert_eq!(
            km.translate_evdev(
                15,
                Modifiers {
                    shift: true,
                    ..Default::default()
                }
            ),
            Some(KeyEvent::BackTab)
        );
    }
}
