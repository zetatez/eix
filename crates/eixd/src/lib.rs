//! `eixd`: the persistent eix daemon.
//!
//! It owns sessions, the SQLite event log and the provider turn loop. Frontends
//! talk to it over a Unix socket using the protocol in `eix-core`.
// The OpenAPI document is one large `json!` literal; the macro expands one
// recursive layer per nesting level and overruns the default limit of 128.
#![recursion_limit = "512"]

pub mod api_catalog;
pub mod asr;
pub mod blob;
pub mod classifier;
pub mod context;
pub mod context_limits;
pub mod fsutil;
pub mod http;
pub mod integration;
pub mod lsp;
mod lsp_install;
pub mod mcp;
pub mod memory;
pub mod model_catalog;
pub mod permissions;
pub mod picker;
pub mod plugin;
pub mod process;
pub mod provider;
pub mod retention;
pub mod revert;
pub mod server;
pub mod snapshot;
pub mod staging;
pub mod store;
pub mod tools;
pub mod worktree;

// Credential storage and leveled logging live in `eix-core` so a frontend can
// read them without linking the daemon. Re-exported here so the daemon's own
// `crate::auth` / `crate::oauth` / `crate::log_info!` paths keep working and
// there is exactly one implementation.
pub use eix_core::auth;
pub use eix_core::log;
pub use eix_core::oauth;
pub use eix_core::{log_debug, log_error, log_info, log_warn};

pub use server::run;
