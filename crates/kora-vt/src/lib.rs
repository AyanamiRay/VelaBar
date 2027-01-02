//! High-throughput VT100/xterm/Kitty terminal state machine for `KoraShell`.
//!
//! Architecture highlights:
//! - Strictly `16 B` `Cell` layout with page-local `u16` `extra_idx` side-table
//! - ASCII ground-state fast-path + Scroll-Out fast-path
//! - Hot-page synchronous reflow + `lz4_flex` cold scrollback compression & lazy reflow
//! - `OSC 7` (CWD), `OSC 133` (Semantic Command Blocks, Jump-to-Last-Failed, Block Diff),
//!   `OSC 9;4` (Task Progress), `DECSET 2026` (Synchronized Output), write-only `OSC 52`,
//!   and Kitty Graphics APC parsing
//! - Hardened Terminal Query Spoofing Guard (`CSI 21 t` blocked, `OSC 52 ?` rejected)

#![forbid(unsafe_code)]

pub mod cell;
pub mod diff;
pub mod page;
pub mod parser;

pub use cell::{Cell, CellFlags, ExtraCellData};
pub use diff::{diff_blocks, DiffLine, DiffOp};
pub use page::{CommandBlock, ScrollbackPool};
pub use parser::{KittyGraphicsEvent, ProgressUpdateEvent, TerminalState, VtEvent};
