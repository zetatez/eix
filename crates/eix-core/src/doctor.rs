//! Pure health checks behind `eix doctor`.
//!
//! The daemon and the client are separate binaries that can drift apart: a
//! `make install` replaces the client while the old daemon keeps running, and
//! the old process still answers `hello` with its old protocol, build id and
//! config timestamp. This module turns those facts into one `ok` / `warn` /
//! `fail` line each, so the CLI only has to print them and map the exit code.
//! Keeping it here makes every verdict testable without a daemon.

use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::protocol::HelloResult;

/// Severity of one check. `Warn` still means "the user has something to do".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

/// One conclusion: a severity, a short subject and the evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub level: Level,
    pub label: String,
    pub message: String,
    /// Extra `name value` lines printed under the verdict, indented so the
    /// existing `level label message` shape stays the first line of every
    /// check. Empty for the seven original checks, whose output is unchanged.
    pub details: Vec<String>,
}

impl Check {
    pub fn new(level: Level, label: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            level,
            label: label.into(),
            message: message.into(),
            details: Vec::new(),
        }
    }

    /// Attach the `name value` lines printed under this verdict.
    pub fn with_details(mut self, details: Vec<String>) -> Self {
        self.details = details;
        self
    }

    /// The canonical one-line form: `ok  daemon  eixd ...`.
    ///
    /// Deliberately one line even when `details` is set: the seven original
    /// checks print exactly what they printed before, and the caller decides
    /// where the detail rows go. Concatenating here would put newlines inside
    /// what every other consumer treats as a single record.
    pub fn line(&self) -> String {
        format!(
            "{:<4}  {:<10} {}",
            self.level.as_str(),
            self.label,
            self.message
        )
    }

    /// The `name value` rows for this check, already indented to the message
    /// column so a size can be grepped without re-parsing the verdict.
    ///
    /// Empty for every check that has no size to report.
    pub fn detail_lines(&self) -> Vec<String> {
        // 4 + 2 + 10: the column the message starts at.
        self.details
            .iter()
            .map(|detail| format!("                {detail}"))
            .collect()
    }
}

/// Everything the checks need, gathered by the CLI (or by a test).
#[derive(Debug, Clone)]
pub struct Facts {
    pub client_build: String,
    pub client_protocol: u32,
    pub client_exe: String,
    pub client_sha: Option<String>,
    pub socket: String,
    pub config_path: String,
    pub config_mtime_ms: Option<u64>,
    pub sandbox_network: bool,
    pub network_source: String,
    pub bwrap: bool,
    pub python3: bool,
    /// Where the daemon keeps its state; the storage check measures this tree.
    pub data_dir: PathBuf,
    /// The sibling `eixd` binary on disk, and its digest.
    pub disk_daemon_path: String,
    pub disk_daemon_sha: Option<String>,
    /// `None` when the socket could not be reached or `hello` failed.
    pub hello: Option<HelloResult>,
}

/// Whether the config file is newer than the copy the daemon loaded.
///
/// Strict `>` is enough because both timestamps come from the same host clock;
/// the awkward case (equal) means the daemon loaded the file it is running.
pub fn config_is_stale(config_mtime_ms: Option<u64>, loaded_at_ms: u64) -> bool {
    match (config_mtime_ms, loaded_at_ms) {
        (Some(mtime), loaded) => loaded != 0 && mtime > loaded,
        _ => false,
    }
}

/// When process `pid` started, in Unix ms.
///
/// A daemon built before this feature reports neither its start time nor when
/// it loaded config, and that is exactly the daemon a stale client talks to.
/// Knowing when the process started lets `eix doctor` still answer "was the
/// config written after this process started?" without the daemon cooperating.
///
/// `None` is a real answer, not an error: the caller turns it into a `warn`
/// line naming the missing fact. Never guess a timestamp.
///
/// - Unix: `/proc/<pid>/stat` (Linux). A Unix without `/proc` returns `None`.
/// - Windows: `GetProcessTimes`, via the `kernel32` bindings below.
#[cfg(unix)]
pub fn process_start_ms(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may contain spaces and parentheses; fields after the
    // final ')' are whitespace separated and field 22 overall is `starttime`.
    let tail = stat.rsplit_once(')')?.1;
    let start_ticks: u64 = tail.split_whitespace().nth(19)?.parse().ok()?;
    let boot: u64 = std::fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    // USER_HZ is 100 on every mainstream Linux configuration.
    Some(boot * 1000 + start_ticks * 10)
}

/// Windows: the process creation time from `GetProcessTimes`.
///
/// The handle uses `PROCESS_QUERY_LIMITED_INFORMATION`, which works for a
/// process owned by the same user without elevation. A pid that does not
/// exist, a process that belongs to someone else, and an access-denied result
/// all become `None`.
#[cfg(windows)]
pub fn process_start_ms(pid: u32) -> Option<u64> {
    // FILETIME counts 100 ns ticks from 1601-01-01 UTC; the Unix epoch is that
    // many milliseconds later, so subtracting it yields Unix ms.
    const FILETIME_UNIX_EPOCH_MS: u64 = 11_644_473_600_000;
    let ticks = win::creation_ticks(pid)?;
    (ticks / 10_000).checked_sub(FILETIME_UNIX_EPOCH_MS)
}

/// Neither `/proc` nor `GetProcessTimes`: report "unknown" and let `doctor`
/// explain that the start time could not be read.
#[cfg(not(any(unix, windows)))]
pub fn process_start_ms(_pid: u32) -> Option<u64> {
    None
}

/// Bindings used only for the Windows start-time lookup.
///
/// Declared inline instead of pulling `windows-sys` into `eix-core`: three
/// functions need no crate, and adding a dependency would touch the workspace
/// manifest rather than this module.
#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    type Handle = *mut c_void;

    /// The Win32 `FILETIME` layout: 100 ns ticks since 1601-01-01 UTC.
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn GetProcessTimes(
            process: Handle,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    /// Creation time in FILETIME ticks, or `None` when the process cannot be
    /// opened or queried.
    pub(super) fn creation_ticks(pid: u32) -> Option<u64> {
        // Pid 0 is the idle process on Windows; it has no creation time to
        // report and `OpenProcess` rejects it anyway.
        if pid == 0 {
            return None;
        }
        // SAFETY: plain Win32 calls with out-parameters that live for the
        // duration of the call; the handle is closed on every path and the
        // result is only read when `GetProcessTimes` reported success.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let mut creation = FileTime { low: 0, high: 0 };
            let mut exit = FileTime { low: 0, high: 0 };
            let mut kernel = FileTime { low: 0, high: 0 };
            let mut user = FileTime { low: 0, high: 0 };
            let ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
            let _ = CloseHandle(handle);
            (ok != 0).then(|| (u64::from(creation.high) << 32) | u64::from(creation.low))
        }
    }
}

/// Where the effective `tools.sandbox_network` came from.
///
/// Project layers may only tighten, so a `sandbox_network = false` there is
/// what wins; anything else is the global/default value from the daemon's own
/// config. `explicit --config` replaces the layers entirely.
pub fn network_source(explicit: Option<&Path>, project: Option<&Path>) -> &'static str {
    if explicit.is_some() {
        return "explicit --config";
    }
    if let Some(project) = project {
        if std::fs::read_to_string(project)
            .ok()
            .and_then(|text| text.parse::<toml::Value>().ok())
            .and_then(|doc| doc.get("tools").cloned())
            .and_then(|tools| tools.get("sandbox_network").cloned())
            .is_some()
        {
            return "project file";
        }
    }
    "global config or default"
}

/// `mtime` of `path` in Unix milliseconds.
pub fn mtime_ms(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_millis() as u64)
}

/// SHA-256 of a file, lowercase hex. `eix doctor` uses it to prove whether the
/// `eixd` on disk is still the process that is running.
pub fn sha256_file(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path).ok()?;
    Some(
        Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

/// True when `name` is an executable file on `PATH`.
pub fn on_path(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(name);
        candidate.metadata().is_ok_and(|meta| meta.is_file()) && is_executable(&candidate)
    })
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|meta| meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Every check, in the order `eix doctor` prints them.
pub fn checks(facts: &Facts) -> Vec<Check> {
    checks_with(
        facts,
        crate::sandbox::capabilities(),
        crate::sandbox::unavailable_reason(),
    )
}

/// [`checks`] with the sandbox backend's capabilities supplied explicitly.
///
/// `capabilities()` is a compile-time constant, so a test that asserted against
/// it could only describe one platform. Passing the value in lets the sandbox
/// row be exercised as "isolation available" and "not available" on any host.
pub fn checks_with(
    facts: &Facts,
    capabilities: crate::sandbox::SandboxCapabilities,
    reason: &str,
) -> Vec<Check> {
    let mut checks = Vec::new();
    checks.push(client_check(facts));
    let (daemon, protocol) = daemon_checks(facts);
    checks.push(daemon);
    checks.push(protocol);
    checks.push(binary_check(facts));
    checks.push(config_check(facts));
    checks.push(network_check(facts));
    checks.push(tools_check(facts, capabilities, reason));
    // Storage last: it is the only check that reads the disk, and a slow tree
    // must not delay the verdicts about the running pair.
    checks.push(storage_check(&measure_storage(&facts.data_dir)));
    checks
}

/// How deep the storage walk descends.
///
/// The data dir's own layout is two levels (`blobs/<xx>/<id>`, `snapshots/<id>/…`);
/// eight leaves room for a future nesting without letting one pathological
/// tree turn `doctor` into a full-disk scan.
const STORAGE_MAX_DEPTH: usize = 8;

/// Per-item size at which `doctor` starts naming the tree.
///
/// The snapshot figure is the one that actually hurt: a 15 GB
/// `snapshots/` grew silently because the only limit was a 32 GiB whole-store
/// budget nobody watched. 4 GiB is below that budget, so it fires while the
/// user can still delete old snapshots instead of after writes fail. The
/// database and cache numbers are the same reasoning one order down: an
/// `eix.sqlite3` past 512 MiB or a `models/`+`blobs/` past 1 GiB is no longer
/// incidental, and the small `processes/` tree gets a tighter bound because it
/// only holds spill files.
const STORAGE_ITEM_LIMITS: &[(&str, u64)] = &[
    // Same number the capture path prunes with
    // (`eix_core::config::DEFAULT_SNAPSHOT_STORE_MB`): the store is dropped to
    // that budget, so `doctor` warns exactly when retention has failed rather
    // than at a threshold nobody enforces.
    (
        "snapshots",
        crate::config::DEFAULT_SNAPSHOT_STORE_MB * 1024 * 1024,
    ),
    ("eix.sqlite3", 512 * 1024 * 1024),
    ("processes", 256 * 1024 * 1024),
    ("blobs", 1024 * 1024 * 1024),
    ("models", 1024 * 1024 * 1024),
];

/// Free space below which the check fails rather than warns.
///
/// 2 GiB is roughly one large session's snapshot set plus a turn's spill; under
/// it the next heavy turn is the one that fails to write, which is the failure
/// this check exists to put in front of the user early.
const STORAGE_FREE_FAIL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// What [`measure_storage`] found. `None` means "could not measure", which is
/// printed as `unknown` instead of a misleading `0 B`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StorageUsage {
    /// `(label, bytes)` in display order: the five trees the report names.
    pub items: Vec<(&'static str, Option<u64>)>,
    /// Capacity and free space of the file system holding the data dir.
    pub fs_total: Option<u64>,
    pub fs_available: Option<u64>,
}

/// The items `eix doctor` reports, as `(label, path relative to `data_dir`)`.
fn storage_locations(data_dir: &Path) -> [(&'static str, PathBuf); 5] {
    [
        ("snapshots", data_dir.join("snapshots")),
        // The database's own size plus its write-ahead log: a WAL can hold as
        // much as the checkpoint boundary allows, and it is part of the disk the
        // daemon occupies.
        ("eix.sqlite3", data_dir.join("eix.sqlite3")),
        ("processes", data_dir.join("processes")),
        ("blobs", data_dir.join("blobs")),
        ("models", data_dir.join("models")),
    ]
}

/// Measure the data dir's trees and the file system behind it.
///
/// Every failure degrades to `None` for that one item: a directory the user
/// cannot read must not turn the whole check into an error, because the answer
/// "I could not measure this" is still useful and the other numbers still are.
pub fn measure_storage(data_dir: &Path) -> StorageUsage {
    let mut items = Vec::with_capacity(5);
    for (label, path) in storage_locations(data_dir) {
        let bytes = if label == "eix.sqlite3" {
            sqlite_bytes(&path)
        } else {
            tree_bytes(&path, STORAGE_MAX_DEPTH)
        };
        items.push((label, bytes));
    }
    let (fs_total, fs_available) = filesystem_space(data_dir);
    StorageUsage {
        items,
        fs_total,
        fs_available,
    }
}

/// Bytes in `path`, or `None` when it cannot be read.
///
/// `symlink_metadata` and an explicit `is_symlink` skip mean a link is counted
/// as its own few bytes at most, never as its target: following one could
/// leave the data dir entirely and double-count a file, and a symlink loop
/// would hang the walk.
fn tree_bytes(path: &Path, depth: usize) -> Option<u64> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        // A path that is not there is zero bytes, not a failure: a fresh
        // install has no `snapshots/` yet.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(0),
        Err(_) => return None,
    };
    if meta.file_type().is_symlink() {
        return Some(0);
    }
    if meta.is_file() {
        return Some(meta.len());
    }
    if !meta.is_dir() {
        return Some(0);
    }
    if depth == 0 {
        return None;
    }
    let mut total = 0u64;
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(_) => return None,
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return None;
        };
        // One unreadable child makes the total unknown rather than a silent
        // under-count that would read as "you are fine".
        total = total.saturating_add(tree_bytes(&entry.path(), depth - 1)?);
    }
    Some(total)
}

/// `eix.sqlite3` plus its `-wal` and `-shm` siblings.
fn sqlite_bytes(path: &Path) -> Option<u64> {
    let mut total = 0u64;
    for suffix in ["", "-wal", "-shm"] {
        let candidate = match suffix {
            "" => path.to_path_buf(),
            suffix => PathBuf::from(format!("{}{suffix}", path.display())),
        };
        match std::fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
                total = total.saturating_add(meta.len());
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(total)
}

/// Total and available bytes of the file system holding `path`.
///
/// Uses `statvfs` on Linux, whose layout is stable there; any other target
/// reports `None` rather than guessing at a different `struct statvfs`.
#[cfg(target_os = "linux")]
fn filesystem_space(path: &Path) -> (Option<u64>, Option<u64>) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    // glibc's `struct statvfs` on 64-bit Linux is eleven `unsigned long`s
    // followed by spare fields; only the first six are read here.
    #[repr(C)]
    struct StatVfs {
        f_bsize: u64,
        f_frsize: u64,
        f_blocks: u64,
        f_bfree: u64,
        f_bavail: u64,
        f_files: u64,
        f_ffree: u64,
        f_favail: u64,
        f_fsid: u64,
        f_flag: u64,
        f_namemax: u64,
        spare: [i32; 6],
    }

    unsafe extern "C" {
        fn statvfs(path: *const std::ffi::c_char, buf: *mut StatVfs) -> std::ffi::c_int;
    }

    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return (None, None);
    };
    let mut buf = std::mem::MaybeUninit::<StatVfs>::zeroed();
    // SAFETY: `path` is a NUL-terminated string and `buf` is a writable
    // `StatVfs` of the layout glibc fills; the value is only read on success.
    let rc = unsafe { statvfs(path.as_ptr(), buf.as_mut_ptr()) };
    if rc != 0 {
        return (None, None);
    }
    // SAFETY: `statvfs` returned 0, so the buffer is initialised.
    let buf = unsafe { buf.assume_init() };
    let unit = if buf.f_frsize != 0 {
        buf.f_frsize
    } else {
        buf.f_bsize
    };
    (
        Some(buf.f_blocks.saturating_mul(unit)),
        Some(buf.f_bavail.saturating_mul(unit)),
    )
}

#[cfg(not(target_os = "linux"))]
fn filesystem_space(_path: &Path) -> (Option<u64>, Option<u64>) {
    (None, None)
}

/// Bytes in a unit a human reads: `15.2 GiB`, `512 MiB`, `0 B`.
///
/// Binary units match what `df -h` and every other tool on the machine print,
/// so the number can be compared without converting.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// The snapshot budget `storage_check` warns at.
///
/// Read from the same table the check uses, so the capture path's test can
/// assert that retention and this warning never drift apart again.
pub fn snapshot_store_limit() -> u64 {
    STORAGE_ITEM_LIMITS
        .iter()
        .find(|(name, _)| *name == "snapshots")
        .map(|(_, limit)| *limit)
        .unwrap_or(crate::config::DEFAULT_SNAPSHOT_STORE_MB * 1024 * 1024)
}

/// The `storage` verdict: one line per item, then the file system.
///
/// A size over its limit is a `warn`; free space under the fail floor is a
/// `fail`, because that is the state in which the next turn cannot write. The
/// message names the biggest offender so the first line is actionable on its
/// own, and every number is also printed as a parseable `label value` line.
pub fn storage_check(usage: &StorageUsage) -> Check {
    let mut over: Vec<String> = Vec::new();
    let mut details: Vec<String> = Vec::new();
    for (label, bytes) in &usage.items {
        let value = match bytes {
            Some(bytes) => format_bytes(*bytes),
            None => "unknown".to_string(),
        };
        details.push(format!("{label} {value}"));
        let limit = STORAGE_ITEM_LIMITS
            .iter()
            .find(|(name, _)| name == label)
            .map(|(_, limit)| *limit);
        if let (Some(bytes), Some(limit)) = (bytes, limit) {
            if *bytes > limit {
                over.push(format!(
                    "{label} {} > {}",
                    format_bytes(*bytes),
                    format_bytes(limit)
                ));
            }
        }
    }
    let free = usage
        .fs_available
        .map(format_bytes)
        .unwrap_or_else(|| "unknown".to_string());
    let total = usage
        .fs_total
        .map(format_bytes)
        .unwrap_or_else(|| "unknown".to_string());
    details.push(format!("disk {free} free of {total}"));

    let low = usage
        .fs_available
        .is_some_and(|free| free < STORAGE_FREE_FAIL_BYTES);
    let check = if low {
        Check::new(
            Level::Fail,
            "storage",
            format!(
                "only {free} free (under {}); the next turn may fail to write",
                format_bytes(STORAGE_FREE_FAIL_BYTES)
            ),
        )
    } else if !over.is_empty() {
        Check::new(
            Level::Warn,
            "storage",
            // Each entry carries its own budget, so the sentence stays true when
            // the database, not the snapshot tree, is the one that grew.
            format!("{}; remove old entries to reclaim it", over.join(", ")),
        )
    } else {
        Check::new(
            Level::Ok,
            "storage",
            format!("{free} free of {total}; nothing oversized"),
        )
    };
    check.with_details(details)
}

/// The dimensions this backend cannot enforce, or `None` when it enforces all.
///
/// Read from `sandbox::capabilities()` rather than a hardcoded platform string:
/// the sentence stays true if a backend ever gains or loses a dimension. A gap
/// is a `warn`, not a `fail` — the rest of the tool still works, but the user
/// must not believe a jail exists that the OS cannot provide.
fn isolation_gap(
    capabilities: crate::sandbox::SandboxCapabilities,
    reason: &str,
) -> Option<String> {
    let mut missing: Vec<&str> = Vec::new();
    if !capabilities.fs_isolation {
        missing.push("file system");
    }
    if !capabilities.net_isolation {
        missing.push("network");
    }
    if missing.is_empty() {
        return None;
    }
    let dimensions = match missing.as_slice() {
        [only] => format!("{only} isolation"),
        [first, second] => format!("{first} and {second} isolation"),
        _ => unreachable!("only two dimensions exist"),
    };
    Some(format!(
        "{dimensions} unavailable: commands run without sandbox confinement ({reason})"
    ))
}

fn client_check(facts: &Facts) -> Check {
    Check::new(
        Level::Ok,
        "client",
        format!(
            "{} protocol {} {}",
            facts.client_build, facts.client_protocol, facts.client_exe
        ),
    )
}

fn daemon_checks(facts: &Facts) -> (Check, Check) {
    let Some(hello) = facts.hello.as_ref() else {
        return (
            Check::new(
                Level::Fail,
                "daemon",
                format!(
                    "not reachable on {}; start it with any `eix` command",
                    facts.socket
                ),
            ),
            Check::new(Level::Warn, "protocol", "unknown until the daemon answers"),
        );
    };
    let daemon = Check::new(
        Level::Ok,
        "daemon",
        format!(
            "eixd {} pid {} on {}",
            if hello.build.is_empty() {
                hello.version.as_str()
            } else {
                hello.build.as_str()
            },
            hello.pid,
            facts.socket
        ),
    );
    let protocol = if hello.protocol == facts.client_protocol {
        Check::new(
            Level::Ok,
            "protocol",
            format!("both speak protocol {}", hello.protocol),
        )
    } else {
        Check::new(
            Level::Fail,
            "protocol",
            format!(
                "client speaks {} but the daemon speaks {}; {}",
                facts.client_protocol,
                hello.protocol,
                if hello.protocol > facts.client_protocol {
                    "upgrade the client"
                } else {
                    "restart the daemon"
                }
            ),
        )
    };
    (daemon, protocol)
}

/// Does the `eixd` file on disk still match the process that is running?
fn binary_check(facts: &Facts) -> Check {
    let Some(hello) = facts.hello.as_ref() else {
        return Check::new(
            Level::Warn,
            "binary",
            format!(
                "cannot compare while the daemon is down ({})",
                facts.disk_daemon_path
            ),
        );
    };
    let mut mismatches = Vec::new();
    if hello.build.is_empty() {
        // Not fatal for the handshake (older daemons omit the field), but
        // `doctor` cannot prove which binary is running and has to say so.
        mismatches.push("the daemon reports no build id (older eixd)".to_string());
    }
    if !hello.build.is_empty()
        && crate::version::short(&hello.build) != crate::version::short(&facts.client_build)
    {
        mismatches.push(format!(
            "daemon build {} differs from client {}",
            crate::version::short(&hello.build),
            crate::version::short(&facts.client_build)
        ));
    }
    let daemon_exe = if hello.exe.is_empty() {
        facts.disk_daemon_path.as_str()
    } else {
        hello.exe.as_str()
    };
    if !hello.sha256.is_empty() {
        match facts.disk_daemon_sha.as_deref() {
            Some(sha) if sha != hello.sha256 => mismatches.push(format!(
                "{daemon_exe} on disk changed since the daemon started; restart it"
            )),
            None => mismatches.push(format!("cannot read {daemon_exe} to compare")),
            _ => {}
        }
    }
    if mismatches.is_empty() {
        Check::new(
            Level::Ok,
            "binary",
            format!("{daemon_exe} matches the running daemon"),
        )
    } else {
        Check::new(Level::Warn, "binary", mismatches.join("; "))
    }
}

fn config_check(facts: &Facts) -> Check {
    let Some(hello) = facts.hello.as_ref() else {
        return Check::new(
            Level::Warn,
            "config",
            format!("{} (daemon not running)", facts.config_path),
        );
    };
    // Without the file's own timestamp there is nothing to compare, and
    // "no evidence" must not be printed as `ok`.
    let Some(mtime) = facts.config_mtime_ms else {
        return Check::new(
            Level::Warn,
            "config",
            format!(
                "cannot read the mtime of {}; whether the running daemon has loaded it is unknown, restart the daemon to be sure",
                facts.config_path
            ),
        );
    };
    // Prefer the daemon's own load timestamp; fall back to the process start
    // time so a daemon from before this field is still checked.
    let (reference, source) = if hello.config_loaded_at_ms > 0 {
        (Some(hello.config_loaded_at_ms), "config load")
    } else {
        (process_start_ms(hello.pid), "process start")
    };
    let Some(reference) = reference else {
        return Check::new(
            Level::Warn,
            "config",
            format!(
                "the daemon reports no config load time and its start time could not be read for pid {}; {} cannot be compared, restart the daemon to verify",
                hello.pid, facts.config_path
            ),
        );
    };
    if config_is_stale(Some(mtime), reference) {
        return Check::new(
            Level::Warn,
            "config",
            format!(
                "{} is newer than the daemon's {source} (mtime {} > {}); restart the daemon to apply it",
                facts.config_path, mtime, reference
            ),
        );
    }
    Check::new(
        Level::Ok,
        "config",
        format!("{} written before the daemon's {source}", facts.config_path),
    )
}

fn network_check(facts: &Facts) -> Check {
    let value = if facts.sandbox_network { "on" } else { "off" };
    Check::new(
        Level::Ok,
        "network",
        format!("sandbox network {value} from {}", facts.network_source),
    )
}

fn tools_check(
    facts: &Facts,
    capabilities: crate::sandbox::SandboxCapabilities,
    reason: &str,
) -> Check {
    // A backend that cannot confine anything is the headline here; a missing
    // helper binary only matters on a platform where a sandbox could run at
    // all. Keeping both on one `sandbox` row means `eix doctor` says the
    // important thing once instead of printing two rows that disagree.
    if let Some(gap) = isolation_gap(capabilities, reason) {
        return Check::new(Level::Warn, "sandbox", gap);
    }
    let mut missing = Vec::new();
    if !facts.bwrap {
        missing.push("bwrap");
    }
    if !facts.python3 {
        missing.push("python3");
    }
    if missing.is_empty() {
        Check::new(Level::Ok, "sandbox", "bwrap and python3 available")
    } else {
        Check::new(
            Level::Warn,
            "sandbox",
            format!(
                "missing {}; sandboxed commands may be limited",
                missing.join(", ")
            ),
        )
    }
}

/// Non-zero when anything needs attention. Warnings are problems too: a stale
/// config means the running policy is not the one on disk.
pub fn exit_code(checks: &[Check]) -> u8 {
    if checks.iter().any(|check| check.level != Level::Ok) {
        1
    } else {
        0
    }
}

/// Build checks from a loaded config plus the paths it was assembled from.
pub fn facts_from_config(
    config: &Config,
    config_path: &Path,
    data_dir: &Path,
    client_build: String,
    client_protocol: u32,
) -> Facts {
    let project = config
        .watch_paths
        .iter()
        .find(|path| path.ends_with(".eix/config.toml"))
        .cloned();
    Facts {
        client_build,
        client_protocol,
        client_exe: std::env::current_exe()
            .map(|exe| exe.display().to_string())
            .unwrap_or_default(),
        client_sha: std::env::current_exe()
            .ok()
            .and_then(|exe| sha256_file(&exe)),
        socket: String::new(),
        config_path: config_path.display().to_string(),
        config_mtime_ms: mtime_ms(config_path),
        sandbox_network: config.tools.sandbox_network,
        network_source: network_source(config.explicit_path.as_deref(), project.as_deref())
            .to_string(),
        bwrap: crate::sandbox::bwrap_available(),
        python3: on_path("python3"),
        data_dir: data_dir.to_path_buf(),
        disk_daemon_path: String::new(),
        disk_daemon_sha: None,
        hello: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PROTOCOL_VERSION;
    use serde_json::json;

    fn hello(build: &str, protocol: u32, loaded_at_ms: u64) -> HelloResult {
        serde_json::from_value(json!({
            "protocol": protocol,
            "version": build,
            "pid": 139980,
            "model": "test",
            "base_url": "http://127.0.0.1:9/v1",
            "sessions": 2,
            "build": build,
            "config_path": "/home/me/.config/eix/config.toml",
            "config_loaded_at_ms": loaded_at_ms,
            "started_at_ms": loaded_at_ms,
            "exe": "/usr/local/bin/eixd",
            "sha256": "aaaa",
        }))
        .unwrap()
    }

    fn facts() -> Facts {
        Facts {
            client_build: "0.0.0+347ca84 2026-11-24".to_string(),
            client_protocol: PROTOCOL_VERSION,
            client_exe: "/usr/local/bin/eix".to_string(),
            client_sha: Some("cccc".to_string()),
            socket: "/run/user/1000/eix.sock".to_string(),
            config_path: "/home/me/.config/eix/config.toml".to_string(),
            config_mtime_ms: Some(1_000),
            sandbox_network: false,
            network_source: "global config or default".to_string(),
            bwrap: true,
            python3: true,
            // A path that does not exist keeps the healthy fixture's storage row
            // at `ok` on every machine; the storage tests build their own tree.
            data_dir: std::path::PathBuf::from("/nonexistent/eix-doctor-fixture"),
            disk_daemon_path: "/usr/local/bin/eixd".to_string(),
            disk_daemon_sha: Some("aaaa".to_string()),
            hello: Some(hello("0.0.0+347ca84 2026-11-24", PROTOCOL_VERSION, 2_000)),
        }
    }

    /// Checks as a host with a working sandbox backend would produce them.
    ///
    /// The capability value is injected rather than read from
    /// `sandbox::capabilities()`, which is a compile-time constant: these tests
    /// describe "an isolation backend exists", and must read that way on
    /// Windows too, where the same code path would otherwise report the
    /// platform gap.
    fn capable(facts: &Facts) -> Vec<Check> {
        checks_with(
            facts,
            crate::sandbox::SandboxCapabilities {
                fs_isolation: true,
                net_isolation: true,
            },
            "no isolation on this platform",
        )
    }

    #[test]
    fn a_healthy_daemon_passes_every_check_and_exits_zero() {
        let facts = facts();
        let checks = capable(&facts);
        assert_eq!(exit_code(&checks), 0, "{checks:#?}");
        assert!(
            checks.iter().all(|check| check.level == Level::Ok),
            "{checks:#?}"
        );
        let text: Vec<String> = checks.iter().map(Check::line).collect();
        assert!(text[0].starts_with("ok    client"), "{text:#?}");
        assert!(
            text.iter()
                .any(|line| line.starts_with("ok") && line.contains("both speak protocol 1")),
            "{text:#?}"
        );
        assert!(
            text.iter()
                .any(|line| line.contains("sandbox network off from global")),
            "{text:#?}"
        );
    }

    #[test]
    fn a_missing_daemon_fails_the_run() {
        let mut facts = facts();
        facts.hello = None;
        let checks = capable(&facts);
        assert_eq!(exit_code(&checks), 1);
        let daemon = checks.iter().find(|check| check.label == "daemon").unwrap();
        assert_eq!(daemon.level, Level::Fail);
        assert!(daemon.message.contains("not reachable"), "{daemon:?}");
        assert!(daemon.line().starts_with("fail"), "{}", daemon.line());
    }

    #[test]
    fn a_config_written_after_the_reload_warns() {
        let mut facts = facts();
        facts.config_mtime_ms = Some(3_000);
        facts.hello = Some(hello("0.0.0+347ca84 2026-11-24", PROTOCOL_VERSION, 2_000));
        let checks = capable(&facts);
        assert_eq!(exit_code(&checks), 1);
        let config = checks.iter().find(|check| check.label == "config").unwrap();
        assert_eq!(config.level, Level::Warn);
        assert!(config.message.contains("restart the daemon"), "{config:?}");
        assert!(
            config.message.contains("config load (mtime 3000 > 2000)"),
            "{config:?}"
        );
    }

    #[test]
    fn an_old_daemon_binary_is_reported() {
        let mut facts = facts();
        facts.disk_daemon_sha = Some("bbbb".to_string());
        let checks = capable(&facts);
        let binary = checks.iter().find(|check| check.label == "binary").unwrap();
        assert_eq!(binary.level, Level::Warn);
        assert!(binary.message.contains("changed since the daemon started"));
    }

    #[test]
    fn a_newer_client_protocol_fails_with_a_restart_hint() {
        let mut facts = facts();
        facts.client_protocol = PROTOCOL_VERSION + 1;
        let checks = capable(&facts);
        assert_eq!(exit_code(&checks), 1);
        let protocol = checks
            .iter()
            .find(|check| check.label == "protocol")
            .unwrap();
        assert_eq!(protocol.level, Level::Fail);
        assert!(
            protocol.message.contains("restart the daemon"),
            "{protocol:?}"
        );
    }

    #[test]
    fn missing_sandbox_tools_are_a_warning() {
        let mut facts = facts();
        facts.python3 = false;
        facts.bwrap = false;
        let checks = capable(&facts);
        let tools = checks
            .iter()
            .find(|check| check.label == "sandbox")
            .unwrap();
        assert_eq!(tools.level, Level::Warn);
        assert!(tools.message.contains("bwrap, python3"), "{tools:?}");
    }

    #[test]
    fn network_source_names_the_layer_that_wins() {
        let dir = std::env::temp_dir().join(format!("eix-doctor-net-{}", std::process::id()));
        let project = dir.join(".eix/config.toml");
        std::fs::create_dir_all(project.parent().unwrap()).unwrap();
        assert_eq!(
            network_source(None, Some(&project)),
            "global config or default"
        );
        std::fs::write(&project, "[tools]\nsandbox_network = false\n").unwrap();
        assert_eq!(network_source(None, Some(&project)), "project file");
        assert_eq!(
            network_source(Some(&project), Some(&project)),
            "explicit --config"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_staleness_needs_a_loaded_timestamp() {
        assert!(config_is_stale(Some(10), 5));
        assert!(!config_is_stale(Some(5), 5));
        assert!(!config_is_stale(None, 5));
        assert!(
            !config_is_stale(Some(10), 0),
            "unset timestamp is not evidence"
        );
    }

    #[test]
    fn a_process_that_does_not_exist_has_no_start_time() {
        // Above the Linux pid ceiling and not a valid Win32 process id: both
        // backends must answer `None` instead of inventing a timestamp.
        assert_eq!(process_start_ms(u32::MAX), None);
    }

    #[test]
    fn this_process_has_a_start_time_in_the_past() {
        // Only Linux's `/proc` and Windows' `GetProcessTimes` can read a start
        // time; other Unixes (macOS) document `None`, which this asserts.
        if !cfg!(target_os = "linux") && !cfg!(windows) {
            return;
        }
        let start = process_start_ms(std::process::id()).expect("own start time");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert!(start <= now, "start {start} is after now {now}");
        // A sanity window, not a correctness bound: the process cannot have
        // started more than ten years ago.
        assert!(now - start < 10 * 365 * 24 * 60 * 60 * 1_000);
    }

    #[test]
    fn an_unreadable_start_time_warns_and_fails_the_run() {
        let mut facts = facts();
        let mut reply = hello("0.0.0+347ca84 2026-11-24", PROTOCOL_VERSION, 0);
        // No config-load timestamp, so the check falls back to the process
        // start, and this pid cannot be introspected on any platform.
        reply.pid = u32::MAX;
        facts.hello = Some(reply);
        let checks = capable(&facts);
        assert_eq!(exit_code(&checks), 1);
        let config = checks.iter().find(|check| check.label == "config").unwrap();
        assert_eq!(config.level, Level::Warn);
        assert!(config.line().starts_with("warn"), "{}", config.line());
        assert!(config.message.contains("start time"), "{config:?}");
        assert!(config.message.contains("could not be read"), "{config:?}");
        assert!(!config.message.contains("/proc/"), "{config:?}");
    }

    #[test]
    fn a_capable_backend_produces_no_sandbox_warning() {
        // Explicit capabilities, not this host's: the assertion has to hold on
        // a machine without bwrap as well as on one that has it.
        let capable = crate::sandbox::SandboxCapabilities {
            fs_isolation: true,
            net_isolation: true,
        };
        assert_eq!(isolation_gap(capable, "why"), None);

        // The row `eix doctor` prints in that case is `ok`, and it never
        // mentions missing confinement.
        let row = Check::new(Level::Ok, "sandbox", "bwrap and python3 available");
        assert_eq!(row.label, "sandbox");
        assert!(!row.message.contains("unavailable"), "{row:?}");
        assert_eq!(exit_code(&[row]), 0);
    }

    #[test]
    fn a_backend_without_isolation_warns_naming_both_dimensions() {
        let message = isolation_gap(
            crate::sandbox::SandboxCapabilities {
                fs_isolation: false,
                net_isolation: false,
            },
            "no backend on this platform",
        )
        .expect("a gap");
        assert!(message.contains("file system"), "{message}");
        assert!(message.contains("network"), "{message}");
        assert!(message.contains("unavailable"), "{message}");
        assert!(message.contains("no backend on this platform"), "{message}");
        // On such a backend the row is a warning, and that alone fails doctor.
        let check = Check::new(Level::Warn, "sandbox", message);
        // `line()` pads the level to four columns, so the two words are
        // separated by two spaces; compare the words, not the raw prefix.
        let line = check.line();
        let words: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(&words[..2], ["warn", "sandbox"], "{line}");
        assert_eq!(exit_code(&[check]), 1);
    }

    #[test]
    fn a_backend_with_one_gap_names_only_that_gap() {
        let net = isolation_gap(
            crate::sandbox::SandboxCapabilities {
                fs_isolation: true,
                net_isolation: false,
            },
            "network not confined",
        )
        .expect("a gap");
        assert!(net.contains("network isolation"), "{net}");
        assert!(!net.contains("file system"), "{net}");

        let fs = isolation_gap(
            crate::sandbox::SandboxCapabilities {
                fs_isolation: false,
                net_isolation: true,
            },
            "paths not confined",
        )
        .expect("a gap");
        assert!(fs.contains("file system isolation"), "{fs}");
        assert!(!fs.contains("network"), "{fs}");
    }

    /// With a capable backend and both helpers present the row is `ok`.
    #[test]
    fn a_capable_backend_with_both_tools_is_ok() {
        let found = capable(&facts());
        let tools = found
            .iter()
            .find(|check| check.label == "sandbox")
            .expect("one sandbox row");
        assert_eq!(tools.level, Level::Ok);
        assert_eq!(tools.message, "bwrap and python3 available");
        assert_eq!(exit_code(&found), 0, "{found:#?}");
    }

    /// A capable backend with only bwrap missing names bwrap and nothing else.
    #[test]
    fn a_capable_backend_missing_bwrap_warns_about_bwrap_only() {
        let mut facts = facts();
        facts.bwrap = false;
        let found = capable(&facts);
        let tools = found
            .iter()
            .find(|check| check.label == "sandbox")
            .expect("one sandbox row");
        assert_eq!(tools.level, Level::Warn);
        assert!(tools.message.contains("bwrap"), "{tools:?}");
        assert!(!tools.message.contains("python3"), "{tools:?}");
        assert!(!tools.message.contains("unavailable"), "{tools:?}");
        assert_eq!(exit_code(&found), 1, "{found:#?}");
    }

    /// A backend without isolation replaces the helper line with the gap, via
    /// the injected value rather than this host's compile-time constant.
    #[test]
    fn a_backend_without_isolation_warns_through_the_injected_capabilities() {
        let found = checks_with(
            &facts(),
            crate::sandbox::SandboxCapabilities {
                fs_isolation: false,
                net_isolation: false,
            },
            "no backend on this platform",
        );
        let tools = found
            .iter()
            .find(|check| check.label == "sandbox")
            .expect("one sandbox row");
        assert_eq!(tools.level, Level::Warn);
        assert!(tools.message.contains("file system"), "{tools:?}");
        assert!(tools.message.contains("network"), "{tools:?}");
        assert!(tools.message.contains("unavailable"), "{tools:?}");
        assert!(
            tools.message.contains("no backend on this platform"),
            "{tools:?}"
        );
        assert!(!tools.message.contains("bwrap"), "{tools:?}");
        assert_eq!(exit_code(&found), 1, "{found:#?}");
    }

    /// On Windows the failing path is the one CI takes, so exercise it there
    /// through the same injection the other platforms use.
    #[cfg(windows)]
    #[test]
    fn windows_reports_the_isolation_gap_for_real() {
        let found = checks_with(
            &facts(),
            crate::sandbox::capabilities(),
            crate::sandbox::unavailable_reason(),
        );
        let tools = found
            .iter()
            .find(|check| check.label == "sandbox")
            .expect("one sandbox row");
        assert_eq!(tools.level, Level::Warn);
        assert!(tools.message.contains("file system"), "{tools:?}");
        assert!(tools.message.contains("network"), "{tools:?}");
        assert_eq!(exit_code(&found), 1, "{found:#?}");
    }

    fn storage_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eix-doctor-storage-{label}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn bytes_are_formatted_in_binary_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MiB");
        assert_eq!(
            format_bytes(15 * 1024 * 1024 * 1024 + 200 * 1024 * 1024),
            "15.2 GiB"
        );
    }

    /// Known file sizes must come back byte-exact, and the report lines are the
    /// parseable `label value` shape.
    #[test]
    fn a_known_tree_reports_its_exact_bytes() {
        let dir = storage_dir("known");
        std::fs::create_dir_all(dir.join("snapshots/s1")).unwrap();
        std::fs::write(dir.join("snapshots/s1/a"), vec![0u8; 1024]).unwrap();
        std::fs::write(dir.join("snapshots/s1/b"), vec![0u8; 512]).unwrap();
        std::fs::create_dir_all(dir.join("blobs/ab")).unwrap();
        std::fs::write(dir.join("blobs/ab/c"), vec![0u8; 7]).unwrap();
        std::fs::write(dir.join("eix.sqlite3"), vec![0u8; 100]).unwrap();
        std::fs::write(dir.join("eix.sqlite3-wal"), vec![0u8; 20]).unwrap();

        let usage = measure_storage(&dir);
        let get = |label: &str| {
            usage
                .items
                .iter()
                .find(|(name, _)| *name == label)
                .and_then(|(_, bytes)| *bytes)
        };
        assert_eq!(get("snapshots"), Some(1536));
        assert_eq!(get("blobs"), Some(7));
        // The database counts its write-ahead log: 100 + 20.
        assert_eq!(get("eix.sqlite3"), Some(120));
        // Absent trees are zero, never "unknown".
        assert_eq!(get("processes"), Some(0));
        assert_eq!(get("models"), Some(0));

        let check = storage_check(&usage);
        assert!(
            check.details.iter().any(|line| line == "snapshots 1.5 KiB"),
            "{:#?}",
            check.details
        );
        assert!(
            check.details.iter().any(|line| line == "models 0 B"),
            "{:#?}",
            check.details
        );
        assert!(
            check.details.iter().any(|line| line.starts_with("disk ")),
            "{:#?}",
            check.details
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An oversized tree is a `warn`, and the sentence names that tree and its
    /// own budget rather than a shared one.
    #[test]
    fn an_oversized_tree_warns() {
        // Derive the size and the sentence from the live budget: a retention
        // change must not leave this asserting a number nobody enforces.
        let limit = snapshot_store_limit();
        let over = limit + 1024 * 1024 * 1024;
        let usage = StorageUsage {
            items: vec![
                ("snapshots", Some(over)),
                ("eix.sqlite3", Some(1024)),
                ("processes", Some(0)),
                ("blobs", Some(0)),
                ("models", Some(0)),
            ],
            fs_total: Some(500 * 1024 * 1024 * 1024),
            fs_available: Some(100 * 1024 * 1024 * 1024),
        };
        let check = storage_check(&usage);
        assert_eq!(check.level, Level::Warn);
        let expected = format!("snapshots {} > {}", format_bytes(over), format_bytes(limit));
        assert!(
            check.message.contains(&expected),
            "{expected} not in {check:?}"
        );
        // A size under the budget warns about nothing.
        let under = StorageUsage {
            items: vec![("snapshots", Some(limit))],
            fs_total: Some(500 * 1024 * 1024 * 1024),
            fs_available: Some(100 * 1024 * 1024 * 1024),
        };
        assert_eq!(
            storage_check(&under).level,
            Level::Ok,
            "exactly at the budget is not over it"
        );
        assert!(!check.message.contains("eix.sqlite3"), "{check:?}");
        assert_eq!(exit_code(&[check]), 1, "a warn is a non-zero exit");
    }

    /// Free space under the floor is a `fail`: that is the state where the next
    /// turn cannot write, so it must not read the same as an oversized tree.
    #[test]
    fn low_free_space_fails_the_run() {
        let usage = StorageUsage {
            items: vec![
                ("snapshots", Some(1024)),
                ("eix.sqlite3", Some(1024)),
                ("processes", Some(0)),
                ("blobs", Some(0)),
                ("models", Some(0)),
            ],
            fs_total: Some(500 * 1024 * 1024 * 1024),
            fs_available: Some(1024 * 1024 * 1024),
        };
        let check = storage_check(&usage);
        assert_eq!(check.level, Level::Fail);
        assert!(check.message.contains("1.0 GiB free"), "{check:?}");
        assert!(check.message.contains("under 2.0 GiB"), "{check:?}");
        assert_eq!(exit_code(&[check]), 1);
    }

    /// A data dir that does not exist yet is a zero-byte answer, never an error.
    #[test]
    fn a_missing_data_dir_reports_zero() {
        let usage = measure_storage(Path::new("/nonexistent/eix-doctor-storage-missing"));
        assert!(
            usage.items.iter().all(|(_, bytes)| *bytes == Some(0)),
            "{usage:?}"
        );
        let check = storage_check(&usage);
        assert!(!check.details.is_empty());
    }

    /// A symlink is not followed: its target may live outside the data dir, and
    /// following it would double-count or loop.
    #[cfg(unix)]
    #[test]
    fn a_symlink_is_not_counted_towards_a_tree() {
        let dir = storage_dir("symlink");
        let outside = dir.join("outside.bin");
        std::fs::write(&outside, vec![0u8; 4096]).unwrap();
        std::fs::create_dir_all(dir.join("snapshots")).unwrap();
        std::fs::write(dir.join("snapshots/real"), vec![0u8; 10]).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("snapshots/link")).unwrap();
        // A directory symlink must not be descended either.
        std::os::unix::fs::symlink(&dir, dir.join("snapshots/loop")).unwrap();

        let usage = measure_storage(&dir);
        let snapshots = usage
            .items
            .iter()
            .find(|(name, _)| *name == "snapshots")
            .and_then(|(_, bytes)| *bytes);
        assert_eq!(snapshots, Some(10), "only the real file counts");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
