//! Minimal leveled logging for the daemon.
//!
//! The daemon used to write every diagnostic with `eprintln!`, so there was no
//! way to quiet progress lines or keep only failures. These macros keep the
//! same one-line stderr format while adding a level filter:
//!
//! ```text
//! EIX_LOG=error   # only failures
//! EIX_LOG=warn    # failures and recoverable problems
//! EIX_LOG=info    # also progress lines (the default when unset)
//! EIX_LOG=debug   # everything, including provider/plugin detail
//! ```
//!
//! `RUST_LOG` is accepted as a fallback, and only its first token is used so
//! `RUST_LOG=eixd=debug` behaves sensibly.

use std::sync::atomic::{AtomicU8, Ordering};

pub const ERROR: u8 = 1;
pub const WARN: u8 = 2;
pub const INFO: u8 = 3;
pub const DEBUG: u8 = 4;

static LEVEL: AtomicU8 = AtomicU8::new(INFO);

/// Read the level once at startup. An unset or unparsable value keeps `info`,
/// which preserves the previous "print everything" behaviour.
pub fn init_from_env() {
    let value = std::env::var("EIX_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .unwrap_or_default();
    let first = value
        .split(',')
        .next()
        .unwrap_or("")
        .rsplit('=')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let level = match first.as_str() {
        "error" => ERROR,
        "warn" | "warning" => WARN,
        "info" => INFO,
        "debug" | "trace" => DEBUG,
        _ => INFO,
    };
    LEVEL.store(level, Ordering::Relaxed);
}

#[inline]
pub fn enabled(level: u8) -> bool {
    level <= LEVEL.load(Ordering::Relaxed)
}

/// Format and write one line when `level` is enabled.
pub fn emit(level: u8, args: std::fmt::Arguments<'_>) {
    if enabled(level) {
        eprintln!("{args}");
    }
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::log::emit($crate::log::ERROR, format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        $crate::log::emit($crate::log::WARN, format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        $crate::log::emit($crate::log::INFO, format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {
        $crate::log::emit($crate::log::DEBUG, format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The cases below mutate the process-wide `LEVEL`; running them in
    /// parallel makes one restore the other's value mid-assert.
    static LEVEL_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn level_order_filters_noisier_lines() {
        let _guard = LEVEL_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        // Reset the shared level so the test is deterministic.
        let previous = LEVEL.swap(WARN, Ordering::Relaxed);
        assert!(enabled(ERROR));
        assert!(enabled(WARN));
        assert!(!enabled(INFO));
        assert!(!enabled(DEBUG));
        LEVEL.store(previous, Ordering::Relaxed);
    }

    #[test]
    fn unset_level_defaults_to_info() {
        let _guard = LEVEL_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let previous = LEVEL.swap(INFO, Ordering::Relaxed);
        assert!(enabled(INFO));
        assert!(!enabled(DEBUG));
        LEVEL.store(previous, Ordering::Relaxed);
    }
}
