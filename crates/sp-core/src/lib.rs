//! Core library for `smooth-panel` — a fast, bug-free Rust taskbar manager for Debian
//! designed to replace `gnome-panel`, inspired by the architecture and CLI UX of `SmooAI/smooth`.

pub mod desktop_entry;
pub mod gnome;
pub mod health;
pub mod ipc;
pub mod logfile;
pub mod lunar;
pub mod paths;
pub mod pinyin;
pub mod proc_tree;
pub mod service;
pub mod settings;
pub mod single_instance;
pub mod supervisor;
pub mod telemetry;
pub mod widgets;
