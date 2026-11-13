//! Libraries the eix TUI is built from.
//!
//! The binary is a thin CLI over this crate: it parses arguments and
//! dispatches to [`tui`], [`acp`] or the client layer. Declaring the modules
//! here rather than in `main.rs` is what lets the TUI's state, view, key and
//! clipboard code be exercised as a library.

pub mod acp;
pub mod client;
pub mod exec;
pub mod tui;
