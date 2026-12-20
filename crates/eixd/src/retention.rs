//! Disk-retention sweeps.
//!
//! Everything here is cheap enough to run on an hourly timer: each pass stats a
//! handful of directories and deletes what the configured window no longer
//! covers. Nothing runs while a value is 0, so every category can be opted out
//! and the defaults stay conservative.
//!
//! The daemon log is the one exception that is not a plain delete. `eixd` is
//! spawned with stdout and stderr pointing at `<data>/eixd.log`, so truncating
//! the path is not enough: the process must reopen the file and adopt the new
//! descriptor, otherwise it keeps writing into the unlinked inode.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Milliseconds in one day, used to turn a day window into a cutoff timestamp.
pub const DAY_MS: i64 = 86_400_000;

/// What one pass removed. Every field is a count, not bytes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub sessions: usize,
    pub snapshots: usize,
    /// Snapshots dropped because a session held more than the per-session cap.
    pub trimmed: usize,
    pub process_logs: usize,
    pub credentials: usize,
    pub rotated_logs: usize,
}

impl Report {
    pub fn is_empty(&self) -> bool {
        *self == Report::default()
    }
}

fn cutoff(days: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(days.saturating_mul(86_400))
}

fn is_older(path: &Path, cutoff: SystemTime) -> bool {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .map(|modified| modified < cutoff)
        .unwrap_or(false)
}

/// Delete `*.log` files under `<root>/<session>/` that predate `days`, then drop
/// session directories that became empty. A running process rewrites its file
/// whenever it produces output, so an active log is never older than the window.
pub fn sweep_process_logs(root: &Path, days: u64) -> usize {
    let cutoff = cutoff(days);
    let Ok(sessions) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for session in sessions.flatten() {
        let dir = session.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path: PathBuf = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("log") {
                continue;
            }
            if !is_older(&path, cutoff) {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        // `remove_dir` only succeeds when the directory is empty, so a session
        // with a live process or fresh logs keeps its directory.
        let _ = std::fs::remove_dir(&dir);
    }
    removed
}

/// Roll `<dir>/<name>` to `<dir>/<name>.<YYYY-MM-DD>` when its last write was on
/// an earlier day. Returns the path of the rotated file, or `None` when the log
/// is already current or absent.
pub fn rotate_log(path: &Path, today: &str) -> Option<PathBuf> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() == 0 {
        return None;
    }
    let modified = meta.modified().ok()?;
    let stamp = day_stamp(modified)?;
    if stamp == today {
        return None;
    }
    let rotated = rotated_path(path, &stamp);
    // A previous pass in the same day already rotated this file.
    if rotated.exists() {
        return None;
    }
    std::fs::rename(path, &rotated).ok()?;
    Some(rotated)
}

fn rotated_path(path: &Path, stamp: &str) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("eixd.log");
    path.with_file_name(format!("{name}.{stamp}"))
}

/// `YYYY-MM-DD` in local time, used for the rotated suffix.
pub fn day_stamp(time: SystemTime) -> Option<String> {
    let local: chrono::DateTime<chrono::Local> = time.into();
    Some(local.format("%Y-%m-%d").to_string())
}

/// Delete `<name>.<stamp>` siblings of `path` older than `days`.
pub fn sweep_rotated_logs(path: &Path, days: u64) -> usize {
    let Some(parent) = path.parent() else {
        return 0;
    };
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return 0;
    };
    let prefix = format!("{name}.");
    let cutoff = cutoff(days);
    let Ok(entries) = std::fs::read_dir(parent) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let candidate = entry.path();
        let Some(file_name) = candidate.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        // The live log has no suffix; `eixd.log-<something>` unrelated files
        // are left alone because the prefix includes the dot.
        if !file_name.starts_with(&prefix) {
            continue;
        }
        if !is_older(&candidate, cutoff) {
            continue;
        }
        if std::fs::remove_file(&candidate).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Point stdout and stderr at `path` again after a rotation.
///
/// The daemon was spawned with both streams redirected to this file, so without
/// this call every later `eprintln!` would land in the renamed inode and vanish
/// once retention deletes it. Failures are ignored: a daemon that cannot reopen
/// its log should keep serving requests.
#[cfg(unix)]
pub fn reopen_std_log(path: &Path) {
    use std::os::unix::io::AsRawFd;

    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    // SAFETY: `dup2` only replaces the descriptor table entry; `file` stays
    // alive until the end of the call, so the fd is valid throughout.
    unsafe {
        libc::dup2(file.as_raw_fd(), libc::STDOUT_FILENO);
        libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO);
    }
}

#[cfg(not(unix))]
pub fn reopen_std_log(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eix-retention-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn age(path: &Path, days: u64) {
        let when = SystemTime::now() - Duration::from_secs(days * 86_400);
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(when))
            .unwrap();
    }

    #[test]
    fn process_logs_past_the_window_are_removed() {
        let root = temp_dir("process");
        let session = root.join("s1");
        std::fs::create_dir_all(&session).unwrap();
        let old = session.join("old.log");
        let fresh = session.join("fresh.log");
        std::fs::write(&old, "x").unwrap();
        std::fs::write(&fresh, "x").unwrap();
        age(&old, 30);

        assert_eq!(sweep_process_logs(&root, 14), 1);
        assert!(!old.exists());
        assert!(fresh.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn process_log_sweep_drops_the_directory_once_it_is_empty() {
        let root = temp_dir("process-empty");
        let session = root.join("s1");
        std::fs::create_dir_all(&session).unwrap();
        let old = session.join("old.log");
        std::fs::write(&old, "x").unwrap();
        age(&old, 30);

        sweep_process_logs(&root, 14);
        assert!(!session.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rotation_keeps_the_previous_day_and_leaves_today_alone() {
        let root = temp_dir("rotate");
        let log = root.join("eixd.log");
        std::fs::write(&log, "old\n").unwrap();
        age(&log, 1);

        let stamp = day_stamp(SystemTime::now()).unwrap();
        let rotated = rotate_log(&log, &stamp).expect("rotated");
        assert!(!log.exists());
        assert!(rotated.exists());
        // A second pass the same day must not rotate again.
        std::fs::write(&log, "new\n").unwrap();
        assert!(rotate_log(&log, &stamp).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rotated_logs_expire_but_the_live_log_survives() {
        let root = temp_dir("rotated");
        let live = root.join("eixd.log");
        let old = root.join("eixd.log.2020-01-01");
        let recent = root.join("eixd.log.2026-01-01");
        for path in [&live, &old, &recent] {
            std::fs::write(path, "x").unwrap();
        }
        age(&old, 30);

        assert_eq!(sweep_rotated_logs(&live, 7), 1);
        assert!(live.exists());
        assert!(!old.exists());
        assert!(recent.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
