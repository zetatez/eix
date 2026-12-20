//! Sandbox backends for `exec_command`.
//!
//! On Unix the backend is bubblewrap: the host stays read-only and only the
//! session's workspace is writable, so a command cannot touch files outside it
//! even when it ignores the path checks used by the file tools. Detection and
//! argument building live here so the daemon and `eix doctor` agree on what is
//! available.
//!
//! Windows has no equivalent. The only mechanism reachable without a new
//! dependency is a Job Object, which can cap CPU and memory but cannot confine
//! the file system or the network, so this build does not pretend otherwise:
//! [`capabilities`] reports no isolation, [`available`] is false, and
//! [`unavailable_reason`] says why. Anything that shows the sandbox state to a
//! user must read those rather than assume "sandboxed" means "contained".

use std::collections::BTreeSet;
use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Host paths mounted read-only inside the sandbox. Missing paths are skipped
/// (`--ro-bind-try`), which keeps this portable across distro layouts.
const READ_ONLY_PATHS: &[&str] = &[
    "/bin", "/etc", "/lib", "/lib32", "/lib64", "/opt", "/run", "/sbin", "/usr", "/var",
];

/// The launcher a sandboxed command is wrapped with.
const BWRAP: &str = "bwrap";

/// Flags that introduce the sandbox itself, before any mount is described.
///
/// `--die-with-parent` ties the jail to the daemon, `--new-session` keeps the
/// terminal out of reach, and the `--unshare-*` trio plus the private `/proc`,
/// `/dev` and `/tmp` make the child see only what is bound for it.
const BWRAP_PROLOGUE: &[&str] = &[
    "--die-with-parent",
    "--new-session",
    "--unshare-pid",
    "--unshare-ipc",
    "--unshare-uts",
    "--proc",
    "/proc",
    "--dev",
    "/dev",
    "--tmpfs",
    SANDBOX_TMP,
];

const FLAG_BIND: &str = "--bind";
const FLAG_RO_BIND: &str = "--ro-bind";
const FLAG_RO_BIND_TRY: &str = "--ro-bind-try";
const FLAG_SETENV: &str = "--setenv";
const FLAG_CHDIR: &str = "--chdir";
const FLAG_UNSHARE_NET: &str = "--unshare-net";
const FLAG_SECCOMP: &str = "--seccomp";

/// Fixed descriptor number used when handing the seccomp BPF program to the
/// sandboxed process. The parent duplicates the pipe onto this number in
/// `pre_exec`, so it does not depend on whatever descriptor numbers the daemon
/// happened to have open, and it survives the `script` wrapper used for TTY
/// commands.
pub const SECCOMP_FD: i32 = 10;
const EMPTY_FILE_SOURCE: &str = "/dev/null";
const PERMS: &str = "--perms";
const TMPFS: &str = "--tmpfs";
const REMOUNT_RO: &str = "--remount-ro";

/// A path that bubblewrap has to mount over but that does not yet exist on the
/// host. The launcher creates the empty file/directory before starting bwrap
/// and removes it once bwrap reports that its mount setup completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyntheticTarget {
    File(PathBuf),
    Directory(PathBuf),
}

impl SyntheticTarget {
    pub fn path(&self) -> &Path {
        match self {
            Self::File(path) | Self::Directory(path) => path,
        }
    }

    pub fn is_dir(&self) -> bool {
        matches!(self, Self::Directory(_))
    }
}

/// The complete bubblewrap invocation plus hosts paths that need temporary
/// mount targets created and cleaned up around spawning.
#[derive(Debug, Clone, Default)]
pub struct BwrapInvocation {
    pub args: Vec<OsString>,
    pub synthetic: Vec<SyntheticTarget>,
}

/// Scratch directory the sandbox exposes as `/tmp` and as `TMPDIR`.
const SANDBOX_TMP: &str = "/tmp";

/// Writable build cache handed to Go, npm and friends, below `$HOME`.
const SANDBOX_CACHE: &str = ".cache/eix/sandbox";

/// What a backend can actually enforce.
///
/// Callers must read this instead of inferring containment from "a sandbox
/// exists": a backend that cannot confine the file system or the network has
/// to say so, or the UI and `eix doctor` will report safety that is not there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxCapabilities {
    /// The command cannot reach paths outside the bound roots.
    pub fs_isolation: bool,
    /// The command cannot open sockets outside the sandbox.
    pub net_isolation: bool,
}

/// Bubblewrap confines both: only the workspace is writable and
/// `--unshare-net` removes the network when the config asks for it.
const UNIX_CAPABILITIES: SandboxCapabilities = SandboxCapabilities {
    fs_isolation: true,
    net_isolation: true,
};

/// Windows can only bound CPU and memory (a Job Object). It cannot confine the
/// file system or the network, so it claims neither.
const WINDOWS_CAPABILITIES: SandboxCapabilities = SandboxCapabilities {
    fs_isolation: false,
    net_isolation: false,
};

/// What the sandbox on this platform enforces.
pub fn capabilities() -> SandboxCapabilities {
    if cfg!(windows) {
        WINDOWS_CAPABILITIES
    } else {
        UNIX_CAPABILITIES
    }
}

/// Whether a sandboxed command can actually be started here.
///
/// False on Windows: a Job Object bounds resources but not reach, so reporting
/// "available" would let `SandboxMode::Required` look satisfied while the
/// command ran unconfined.
pub fn available() -> bool {
    if cfg!(windows) {
        false
    } else {
        bwrap_available()
    }
}

/// How to start a command inside the sandbox.
///
/// `args` is the literal argv, `env` is for backends that pass environment
/// outside the argv (bwrap carries its own `--setenv` instead, so it leaves
/// this empty), and `capabilities` is what the backend can actually enforce.
pub struct SandboxPlan {
    /// Launcher to run, followed by `args`.
    pub program: OsString,
    /// Arguments for `program`, in order.
    pub args: Vec<OsString>,
    /// Environment the backend sets out-of-band. Empty for bwrap.
    pub env: Vec<(OsString, OsString)>,
    /// What this backend enforces, so callers never assume more.
    pub capabilities: SandboxCapabilities,
    /// Missing paths the caller must create before spawning and clean up after
    /// bwrap has mounted over them.
    pub synthetic: Vec<SyntheticTarget>,
    /// The plan includes a seccomp filter on [`SECCOMP_FD`].
    pub seccomp: bool,
}

/// Build the plan for this platform, or say why there is none.
///
/// Windows has no backend here: `windows-sys`/`windows` are not declared by
/// this crate, and adding a dependency is out of scope for the sandbox split.
/// Returning an error keeps `SandboxMode::Required` honest instead of letting
/// it look satisfied.
pub fn plan(
    workspace: &Path,
    chdir: &Path,
    network: bool,
    read_paths: &[PathBuf],
    writable_roots: &[PathBuf],
    protected: &[PathBuf],
) -> Result<SandboxPlan, String> {
    if !cfg!(unix) {
        return Err(unavailable_reason().to_string());
    }
    let invocation = bwrap_invocation(
        workspace,
        chdir,
        network,
        read_paths,
        writable_roots,
        protected,
        &[],
    );
    Ok(SandboxPlan {
        program: BWRAP.into(),
        args: invocation.args,
        env: Vec::new(),
        capabilities: capabilities(),
        synthetic: invocation.synthetic,
        seccomp: seccomp_filter().is_some(),
    })
}

/// True when an executable `bwrap` is on `PATH`. Cached because permission
/// checks call this for every sandboxed command, while installing or removing
/// bwrap during a daemon's lifetime is not a supported workflow.
pub fn bwrap_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let Some(path) = env::var_os("PATH") else {
            return false;
        };
        env::split_paths(&path).any(|dir| is_executable(&dir.join("bwrap")))
    })
}

/// Human-readable backend status used by `eix doctor`.
pub fn status() -> &'static str {
    if cfg!(windows) {
        "unsupported on Windows (no file-system or network isolation)"
    } else if bwrap_available() {
        "bubblewrap available"
    } else if cfg!(target_os = "macos") {
        "unsupported on macOS (bubblewrap is Linux-only)"
    } else {
        "bubblewrap missing"
    }
}

/// Why `SandboxMode::Required` cannot start a sandboxed command.
pub fn unavailable_reason() -> &'static str {
    if cfg!(windows) {
        "the OS sandbox is unavailable on Windows: a Job Object can bound CPU \
         and memory but cannot confine the file system or the network"
    } else if cfg!(target_os = "macos") {
        "the OS sandbox is unavailable on macOS (bubblewrap is Linux-only)"
    } else {
        "bwrap is not installed or not executable"
    }
}

/// The user's home directory, when it exists.
pub fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_dir())
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Arguments for `bwrap` that expose the system read-only, `workspace` (and
/// its extra writable roots) read-write, and start in `chdir`.
///
/// `read_paths` are mounted read-only individually (toolchain caches by
/// default). The whole home directory is deliberately not mounted.
///
/// `protected` are paths inside the writable roots that stay read-only (for
/// example `.git` or `.ssh`). They are bound after the workspace so the later
/// mount wins; missing or symlinked protected paths are hidden instead so they
/// cannot redirect a mount or be recreated by the command.
///
/// `deny_globs` are workspace-relative or absolute glob patterns whose matches
/// are masked after every bind, so a sandboxed command cannot read them.
pub fn bwrap_args(
    workspace: &Path,
    chdir: &Path,
    network: bool,
    read_paths: &[PathBuf],
    writable_roots: &[PathBuf],
    protected: &[PathBuf],
) -> Vec<OsString> {
    bwrap_args_with_deny(
        workspace,
        chdir,
        network,
        read_paths,
        writable_roots,
        protected,
        &[],
    )
}

/// Like [`bwrap_args`], with explicit workspace deny globs.
pub fn bwrap_args_with_deny(
    workspace: &Path,
    chdir: &Path,
    network: bool,
    read_paths: &[PathBuf],
    writable_roots: &[PathBuf],
    protected: &[PathBuf],
    deny_globs: &[String],
) -> Vec<OsString> {
    bwrap_invocation(
        workspace,
        chdir,
        network,
        read_paths,
        writable_roots,
        protected,
        deny_globs,
    )
    .args
}

/// Like [`bwrap_args`], returning the temporary mount targets the caller must
/// create before spawning and remove after bubblewrap's setup notice.
pub fn bwrap_invocation(
    workspace: &Path,
    chdir: &Path,
    network: bool,
    read_paths: &[PathBuf],
    writable_roots: &[PathBuf],
    protected: &[PathBuf],
    deny_globs: &[String],
) -> BwrapInvocation {
    bwrap_invocation_with_home(
        home_dir().as_deref(),
        workspace,
        chdir,
        network,
        read_paths,
        writable_roots,
        protected,
        deny_globs,
    )
}

/// [`bwrap_invocation`] with the home directory supplied.
///
/// `None` means "no home": the build cache is not mounted and `HOME` points at
/// the sandbox scratch directory. Tests pass an explicit value so the argv does
/// not depend on the machine running them.
#[allow(clippy::too_many_arguments)]
fn bwrap_invocation_with_home(
    home: Option<&Path>,
    workspace: &Path,
    chdir: &Path,
    network: bool,
    read_paths: &[PathBuf],
    writable_roots: &[PathBuf],
    protected: &[PathBuf],
    deny_globs: &[String],
) -> BwrapInvocation {
    let mut args: Vec<OsString> = BWRAP_PROLOGUE.iter().map(OsString::from).collect();

    for path in READ_ONLY_PATHS {
        args.push(FLAG_RO_BIND_TRY.into());
        args.push((*path).into());
        args.push((*path).into());
    }
    for path in read_paths {
        if path.exists() {
            args.push(FLAG_RO_BIND_TRY.into());
            args.push(path.as_os_str().to_owned());
            args.push(path.as_os_str().to_owned());
        }
    }
    // Tool caches are often mounted read-only (`~/.cache`), but Go, npm and
    // friends abort when they cannot open their build cache for writing. Give
    // them a persistent writable cache below the eix data cache instead of
    // forcing the agent to discover `GOCACHE=...` through trial and error.
    if let Some(cache) = home
        .map(|home| home.join(SANDBOX_CACHE))
        .filter(|cache| std::fs::create_dir_all(cache).is_ok())
    {
        args.push(FLAG_BIND.into());
        args.push(cache.as_os_str().to_owned());
        args.push(cache.as_os_str().to_owned());
        args.push(FLAG_SETENV.into());
        args.push("XDG_CACHE_HOME".into());
        args.push(cache.as_os_str().to_owned());
        args.push(FLAG_SETENV.into());
        args.push("GOCACHE".into());
        args.push(cache.join("go-build").into_os_string());
    }
    if !network {
        args.push(FLAG_UNSHARE_NET.into());
    }

    // Extra writable roots are bound before the workspace. The workspace bind
    // comes last so it stays writable even when it sits under a read-only path.
    for path in writable_roots {
        if path.exists() {
            args.push(FLAG_BIND.into());
            args.push(path.as_os_str().to_owned());
            args.push(path.as_os_str().to_owned());
        }
    }
    args.push(FLAG_BIND.into());
    args.push(workspace.as_os_str().to_owned());
    args.push(workspace.as_os_str().to_owned());

    let mut synthetic = Vec::new();
    // Protected paths are re-bound read-only *after* the writable workspace so
    // the more specific mount wins: a command can still read `.git`, but a
    // rewrite of its contents fails instead of silently corrupting the repo.
    // Symlinks cannot be mount destinations in bwrap, and a missing path would
    // let the command create it, so both cases are masked instead.
    for path in protected {
        mask_protected_path(path, &mut args, &mut synthetic);
    }
    // Explicit deny globs are applied last, after read-only protected binds, so
    // a denied file inside `.git` or a cache is still hidden.
    for path in expand_deny_globs(workspace, deny_globs) {
        mask_existing_or_missing(&path, false, &mut args, &mut synthetic, true);
    }
    synthetic.sort_by(|left, right| {
        left.path()
            .cmp(right.path())
            .then_with(|| left.is_dir().cmp(&right.is_dir()))
    });
    synthetic.dedup();

    args.push(FLAG_CHDIR.into());
    args.push(chdir.as_os_str().to_owned());
    args.push(FLAG_SETENV.into());
    args.push("TMPDIR".into());
    args.push(SANDBOX_TMP.into());
    // Keep the real HOME when any read cache lives below it so cargo/rustup
    // find their caches; otherwise point HOME at the sandbox scratch dir.
    let has_home_read_path = home.is_some_and(|home| {
        read_paths
            .iter()
            .any(|path| path == home || path.starts_with(home))
    });
    if let Some(home) = home.filter(|_| has_home_read_path) {
        args.push(FLAG_SETENV.into());
        args.push("HOME".into());
        args.push(home.as_os_str().to_owned());
    } else {
        args.push(FLAG_SETENV.into());
        args.push("HOME".into());
        args.push(SANDBOX_TMP.into());
    }
    if seccomp_filter().is_some() {
        args.push(FLAG_SECCOMP.into());
        args.push(SECCOMP_FD.to_string().into());
    }
    BwrapInvocation { args, synthetic }
}

/// Mask an existing file/directory, or record a temporary placeholder for a
/// path that does not exist yet. `mask` directories with a 000 tmpfs and files
/// with `/dev/null`, leaving the host tree untouched apart from the temporary
/// placeholder itself.
fn mask_existing_or_missing(
    path: &Path,
    prefer_dir: bool,
    args: &mut Vec<OsString>,
    synthetic: &mut Vec<SyntheticTarget>,
    hide: bool,
) {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if let Ok(target) = std::fs::canonicalize(path) {
                mask_existing_or_missing(&target, prefer_dir, args, synthetic, hide);
            } else if let Ok(link) = std::fs::read_link(path) {
                let target = if link.is_absolute() {
                    link
                } else {
                    path.parent().unwrap_or(Path::new("/")).join(link)
                };
                let target = normalize_lexical_path(&target);
                mask_missing_path(&target, prefer_dir, args, synthetic);
            }
        }
        Ok(meta) if meta.is_dir() => {
            args.push(PERMS.into());
            args.push("000".into());
            args.push(TMPFS.into());
            args.push(path.as_os_str().to_owned());
            args.push(REMOUNT_RO.into());
            args.push(path.as_os_str().to_owned());
        }
        Ok(_) => {
            if hide {
                args.push(FLAG_RO_BIND.into());
                args.push(EMPTY_FILE_SOURCE.into());
                args.push(path.as_os_str().to_owned());
            } else {
                args.push(FLAG_RO_BIND.into());
                args.push(path.as_os_str().to_owned());
                args.push(path.as_os_str().to_owned());
            }
        }
        Err(_) => {
            if hide {
                mask_missing_path(path, prefer_dir, args, synthetic);
            }
        }
    }
}

/// Mask a protected path: existing normal paths become read-only binds,
/// symlinks are resolved and their target is masked, and missing paths get a
/// placeholder mask so a command cannot create them inside the writable tree.
fn mask_protected_path(
    path: &Path,
    args: &mut Vec<OsString>,
    synthetic: &mut Vec<SyntheticTarget>,
) {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let prefer_dir = protected_path_is_dir(path);
            if let Ok(target) = std::fs::canonicalize(path) {
                mask_existing_or_missing(&target, prefer_dir, args, synthetic, true);
            } else if let Ok(link) = std::fs::read_link(path) {
                let target = if link.is_absolute() {
                    link
                } else {
                    path.parent().unwrap_or(Path::new("/")).join(link)
                };
                let target = normalize_lexical_path(&target);
                mask_missing_path(&target, prefer_dir, args, synthetic);
            }
        }
        Ok(_) => {
            args.push(FLAG_RO_BIND.into());
            args.push(path.as_os_str().to_owned());
            args.push(path.as_os_str().to_owned());
        }
        Err(_) => {
            let prefer_dir = protected_path_is_dir(path);
            mask_missing_path(path, prefer_dir, args, synthetic);
        }
    }
}

fn mask_missing_path(
    path: &Path,
    prefer_dir: bool,
    args: &mut Vec<OsString>,
    synthetic: &mut Vec<SyntheticTarget>,
) {
    // Mask the first missing component under an existing parent; creating
    // deeper parents would mutate the host tree more than needed.
    let mut target = path.to_path_buf();
    while !target.exists() {
        match target.parent() {
            Some(parent) if parent.exists() && !parent.as_os_str().is_empty() => break,
            Some(parent) if !parent.as_os_str().is_empty() => target = parent.to_path_buf(),
            _ => return,
        }
    }
    if target.exists() {
        // Another launch created it between the check and now.
        mask_existing_or_missing(&target, prefer_dir, args, synthetic, true);
        return;
    }
    let directory = if target == path {
        prefer_dir || protected_path_is_dir(path)
    } else {
        true
    };
    let entry = if directory {
        SyntheticTarget::Directory(target.clone())
    } else {
        SyntheticTarget::File(target.clone())
    };
    synthetic.push(entry);
    if directory {
        args.push(PERMS.into());
        args.push("000".into());
        args.push(TMPFS.into());
        args.push(target.as_os_str().to_owned());
        args.push(REMOUNT_RO.into());
        args.push(target.as_os_str().to_owned());
    } else {
        args.push(FLAG_RO_BIND.into());
        args.push(EMPTY_FILE_SOURCE.into());
        args.push(target.as_os_str().to_owned());
    }
}

fn protected_path_is_dir(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some(".git" | ".eix" | ".agents" | ".codex" | ".aws" | ".ssh" | ".config" | ".cache")
    )
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        use std::path::Component;
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn expand_tilde(pattern: &str) -> String {
    if pattern == "~" {
        return home_dir()
            .map(|home| home.to_string_lossy().into_owned())
            .unwrap_or_else(|| "~".to_string());
    }
    if let Some(rest) = pattern.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return format!("{}/{}", home.to_string_lossy().trim_end_matches('/'), rest);
        }
    }
    pattern.to_string()
}

/// Expand configured deny globs under `workspace`, following symlink targets
/// so a readable alias cannot bypass a masked match.
fn expand_deny_globs(workspace: &Path, patterns: &[String]) -> Vec<PathBuf> {
    const MAX_MATCHES: usize = 4_000;
    let mut matches = BTreeSet::new();
    for raw in patterns {
        let pattern = expand_tilde(raw.trim());
        if pattern.is_empty() {
            continue;
        }
        let absolute = if Path::new(&pattern).is_absolute() {
            PathBuf::from(&pattern)
        } else {
            workspace.join(&pattern)
        };
        let normalized = absolute.to_string_lossy().replace('\\', "/");
        let first_glob = normalized
            .char_indices()
            .find_map(|(index, ch)| matches!(ch, '*' | '?' | '[' | ']').then_some(index));
        let Some(first_glob) = first_glob else {
            let path = PathBuf::from(&normalized);
            add_deny_match(&path, &mut matches);
            continue;
        };
        let static_prefix = &normalized[..first_glob];
        if static_prefix.is_empty() || static_prefix == "/" {
            continue;
        }
        let root_end = if static_prefix.ends_with('/') {
            static_prefix.len() - 1
        } else {
            static_prefix.rfind('/').unwrap_or(0)
        };
        let search_root = if root_end == 0 {
            PathBuf::from("/")
        } else {
            PathBuf::from(&normalized[..root_end])
        };
        if search_root == Path::new("/") {
            continue;
        }
        let glob = &normalized[root_end + 1..];
        if glob.is_empty() || !search_root.is_dir() {
            continue;
        }
        let mut stack = vec![search_root.clone()];
        while let Some(dir) = stack.pop() {
            if matches.len() >= MAX_MATCHES {
                break;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let relative = path
                    .strip_prefix(&search_root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                if crate::config::glob_match(glob, &relative) {
                    add_deny_match(&path, &mut matches);
                    if matches.len() >= MAX_MATCHES {
                        break;
                    }
                }
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    stack.push(path);
                }
            }
        }
    }
    matches.into_iter().collect()
}

fn add_deny_match(path: &Path, matches: &mut BTreeSet<PathBuf>) {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            matches.insert(path.to_path_buf());
            if meta.file_type().is_symlink() {
                if let Ok(target) = std::fs::canonicalize(path) {
                    matches.insert(target);
                }
            }
        }
        // A literal denied path that does not exist yet must still be masked;
        // otherwise the sandboxed command could create it and read it back.
        Err(_) => {
            matches.insert(path.to_path_buf());
        }
    }
}

/// Build the minimal Linux seccomp BPF program: deny io_uring and AF_VSOCK
/// sockets with EPERM, allow everything else. `None` on unsupported targets.
pub fn seccomp_filter() -> Option<Vec<u8>> {
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    ))]
    {
        Some(build_seccomp_filter())
    }
    #[cfg(not(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )))]
    {
        None
    }
}

#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )
))]
fn build_seccomp_filter() -> Vec<u8> {
    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JMP_JEQ_K: u16 = 0x15;
    const BPF_RET_K: u16 = 0x06;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    const EPERM: u32 = 1;
    const AF_VSOCK: u32 = 40;
    const ARG0_LOW_OFFSET: u32 = 16;

    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xC000_003E;
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    const AUDIT_ARCH: u32 = 0xC000_00B7;

    #[cfg(target_arch = "x86_64")]
    const SOCKET: u32 = 41;
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    const SOCKET: u32 = 198;
    #[cfg(target_arch = "x86_64")]
    const SOCKETPAIR: u32 = 53;
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    const SOCKETPAIR: u32 = 199;
    const IO_URING_SETUP: u32 = 425;
    const IO_URING_ENTER: u32 = 426;
    const IO_URING_REGISTER: u32 = 427;

    fn ins(code: u16, jt: u8, jf: u8, k: u32) -> [u8; 8] {
        let mut out = [0u8; 8];
        out[0..2].copy_from_slice(&code.to_ne_bytes());
        out[2] = jt;
        out[3] = jf;
        out[4..8].copy_from_slice(&k.to_ne_bytes());
        out
    }
    fn jeq(k: u32, jt: u8, jf: u8) -> [u8; 8] {
        ins(BPF_JMP_JEQ_K, jt, jf, k)
    }
    fn ret(k: u32) -> [u8; 8] {
        ins(BPF_RET_K, 0, 0, k)
    }
    fn deny_syscall(program: &mut Vec<[u8; 8]>, nr: u32) {
        program.push(jeq(nr, 0, 1));
        program.push(ret(SECCOMP_RET_ERRNO | EPERM));
    }
    fn deny_vsock(program: &mut Vec<[u8; 8]>, nr: u32) {
        program.push(jeq(nr, 0, 4));
        program.push(ins(BPF_LD_W_ABS, 0, 0, ARG0_LOW_OFFSET));
        program.push(jeq(AF_VSOCK, 0, 1));
        program.push(ret(SECCOMP_RET_ERRNO | EPERM));
        program.push(ret(SECCOMP_RET_ALLOW));
    }

    // Verify the syscall ABI first; a mismatched architecture fails closed.
    let mut program: Vec<[u8; 8]> = vec![
        ins(BPF_LD_W_ABS, 0, 0, 4),
        jeq(AUDIT_ARCH, 1, 0),
        ret(SECCOMP_RET_ERRNO | EPERM),
        ins(BPF_LD_W_ABS, 0, 0, 0),
    ];
    for nr in [IO_URING_SETUP, IO_URING_ENTER, IO_URING_REGISTER] {
        deny_syscall(&mut program, nr);
    }
    deny_vsock(&mut program, SOCKET);
    deny_vsock(&mut program, SOCKETPAIR);
    #[cfg(target_arch = "x86_64")]
    for nr in [
        IO_URING_SETUP | 0x4000_0000,
        IO_URING_ENTER | 0x4000_0000,
        IO_URING_REGISTER | 0x4000_0000,
        SOCKET | 0x4000_0000,
        SOCKETPAIR | 0x4000_0000,
    ] {
        deny_syscall(&mut program, nr);
    }
    program.push(ret(SECCOMP_RET_ALLOW));
    program.into_iter().flatten().collect()
}

/// A pipe read descriptor carrying bytes bwrap should consume, kept open with
/// close-on-exec in the parent and duplicated onto a fixed descriptor in the
/// child by the caller's `pre_exec` hook.
#[cfg(unix)]
pub struct InheritPipe {
    fd: i32,
}

#[cfg(unix)]
impl InheritPipe {
    pub fn with_bytes(data: &[u8]) -> std::io::Result<Self> {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` points at two valid integers.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let set_cloexec = |fd: i32| -> std::io::Result<()> {
            // SAFETY: fcntl with valid fd and flags.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        };
        for fd in fds {
            if let Err(err) = set_cloexec(fd) {
                // SAFETY: both descriptors belong to this pipe.
                unsafe {
                    libc::close(fds[0]);
                    libc::close(fds[1]);
                }
                return Err(err);
            }
        }
        let mut written = 0usize;
        while written < data.len() {
            // SAFETY: remaining slice is valid and `fds[1]` is the write end.
            let result = unsafe {
                libc::write(
                    fds[1],
                    data[written..].as_ptr().cast(),
                    data.len() - written,
                )
            };
            if result < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                // SAFETY: close both ends on failure.
                unsafe {
                    libc::close(fds[0]);
                    libc::close(fds[1]);
                }
                return Err(err);
            }
            written += result as usize;
        }
        // SAFETY: closing the write end signals EOF to the reader.
        unsafe {
            libc::close(fds[1]);
        }
        Ok(Self { fd: fds[0] })
    }

    pub fn raw_fd(&self) -> i32 {
        self.fd
    }
}

#[cfg(unix)]
impl Drop for InheritPipe {
    fn drop(&mut self) {
        // SAFETY: `fd` is owned by this guard.
        unsafe {
            libc::close(self.fd);
        }
    }
}

/// Duplicate `source` onto `target` and make sure it survives exec.
#[cfg(unix)]
pub fn inherit_as(source: i32, target: i32) -> std::io::Result<()> {
    // SAFETY: plain descriptor syscalls; called from pre_exec after fork.
    if unsafe { libc::dup2(source, target) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // dup2 clears close-on-exec on the new descriptor; also clear it if source
    // and target were the same descriptor.
    // SAFETY: valid descriptor and fcntl flags.
    let flags = unsafe { libc::fcntl(target, libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(target, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Tests helper wrapper kept private to this module.
#[cfg(test)]
fn bwrap_args_with_home(
    home: Option<&Path>,
    workspace: &Path,
    chdir: &Path,
    network: bool,
    read_paths: &[PathBuf],
    writable_roots: &[PathBuf],
    protected: &[PathBuf],
) -> Vec<OsString> {
    bwrap_invocation_with_home(
        home,
        workspace,
        chdir,
        network,
        read_paths,
        writable_roots,
        protected,
        &[],
    )
    .args
}

/// Run a trivial command through the same `bwrap` invocation the daemon uses.
///
/// `bwrap_available()` only proves the binary exists; user namespaces can still
/// be disabled or the mounts can fail. `eix sandbox check` reports this probe
/// separately so a green "available" line is not mistaken for a working jail.
pub fn probe(workspace: &Path) -> Result<(), String> {
    if !available() {
        return Err(unavailable_reason().to_string());
    }
    let plan = plan(workspace, workspace, false, &[], &[], &[])?;
    let mut command = std::process::Command::new(&plan.program);
    command
        .args(&plan.args)
        .arg("--")
        .arg("/bin/sh")
        .arg("-c")
        .arg("printf eix-sandbox-ok");
    let _seccomp = install_seccomp_pipe(&mut command);
    let output = command
        .output()
        .map_err(|err| format!("cannot run bwrap: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("bwrap exited unsuccessfully");
        return Err(detail.trim().to_string());
    }
    if !String::from_utf8_lossy(&output.stdout).contains("eix-sandbox-ok") {
        return Err("sandbox probe produced no output".to_string());
    }
    Ok(())
}

/// Non-Unix builds have no seccomp filter to attach.
#[cfg(not(unix))]
fn install_seccomp_pipe(_command: &mut std::process::Command) -> Option<()> {
    None
}

/// Attach the seccomp pipe to a `std::process::Command`, returning the parent
/// guard that must live until the process has been spawned.
#[cfg(unix)]
fn install_seccomp_pipe(command: &mut std::process::Command) -> Option<InheritPipe> {
    use std::os::unix::process::CommandExt;
    let filter = seccomp_filter()?;
    let pipe = InheritPipe::with_bytes(&filter).ok()?;
    let source = pipe.raw_fd();
    // SAFETY: the child hook only performs async-signal-safe dup2/fcntl calls.
    unsafe {
        command.pre_exec(move || inherit_as(source, SECCOMP_FD));
    }
    Some(pipe)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn binds_the_workspace_writable_and_caches_read_only() {
        let workspace = Path::new("/home/me/project");
        let cache = PathBuf::from("/tmp/eix-sandbox-cache-test");
        let _ = std::fs::create_dir_all(&cache);
        let args = text(&bwrap_args(
            workspace,
            workspace,
            true,
            std::slice::from_ref(&cache),
            &[],
            &[],
        ));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--bind", "/home/me/project"]),
            "{args:?}"
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--ro-bind-try", "/usr"]),
            "{args:?}"
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--ro-bind-try", "/tmp/eix-sandbox-cache-test"]),
            "{args:?}"
        );
        assert!(
            !args
                .windows(2)
                .any(|pair| pair == ["--ro-bind-try", "/home/me"]),
            "the whole home directory must not be mounted: {args:?}"
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--chdir", "/home/me/project"]),
            "{args:?}"
        );
        assert!(!args.iter().any(|arg| arg == "--unshare-net"), "{args:?}");
        assert!(args.iter().any(|arg| arg == "--die-with-parent"));
    }

    #[test]
    fn gives_build_tools_a_writable_cache() {
        if home_dir().is_none() {
            return;
        }
        let args = text(&bwrap_args(
            Path::new("/w"),
            Path::new("/w"),
            true,
            &[],
            &[],
            &[],
        ));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--setenv", "XDG_CACHE_HOME"]),
            "{args:?}"
        );
        assert!(
            args.windows(2).any(|pair| pair == ["--setenv", "GOCACHE"]),
            "{args:?}"
        );
    }

    #[test]
    fn hides_home_behind_a_scratch_directory_when_no_cache_is_mounted() {
        let args = text(&bwrap_args(
            Path::new("/w"),
            Path::new("/w"),
            true,
            &[],
            &[],
            &[],
        ));
        let ro_binds = args.iter().filter(|arg| *arg == "--ro-bind-try").count();
        assert_eq!(ro_binds, READ_ONLY_PATHS.len(), "{args:?}");
        assert!(
            args.windows(2).any(|pair| pair == ["--setenv", "HOME"]),
            "{args:?}"
        );
    }

    #[test]
    fn can_keep_the_network_private() {
        let args = text(&bwrap_args(
            Path::new("/w"),
            Path::new("/w"),
            false,
            &[],
            &[],
            &[],
        ));
        assert!(args.iter().any(|arg| arg == "--unshare-net"), "{args:?}");
    }

    #[test]
    fn the_network_flag_never_touches_the_mounts() {
        // The flag only adds or omits `--unshare-net`; filesystem isolation is
        // identical either way, so opening the network cannot widen file reach.
        let open = text(&bwrap_args(
            Path::new("/w"),
            Path::new("/w"),
            true,
            &[],
            &[],
            &[],
        ));
        let closed = text(&bwrap_args(
            Path::new("/w"),
            Path::new("/w"),
            false,
            &[],
            &[],
            &[],
        ));
        assert!(!open.iter().any(|arg| arg == "--unshare-net"), "{open:?}");
        assert!(
            closed.iter().any(|arg| arg == "--unshare-net"),
            "{closed:?}"
        );
        for args in [&open, &closed] {
            assert!(
                args.windows(3)
                    .any(|win| win[0] == "--bind" && win[1] == "/w" && win[2] == "/w"),
                "workspace stays writable: {args:?}"
            );
            assert_eq!(
                args.iter().filter(|arg| *arg == "--ro-bind-try").count(),
                READ_ONLY_PATHS.len(),
                "read-only roots unchanged: {args:?}"
            );
        }
    }

    /// Proves the flag reaches the kernel rather than only the argv: a real
    /// `bwrap` run reaches a loopback port only while the network is attached.
    ///
    /// Skipped (not faked) when bwrap or python3 is missing, since there is then
    /// no jail to observe.
    #[test]
    fn the_network_flag_really_controls_a_tcp_connect() {
        use std::net::TcpListener;

        if !bwrap_available() {
            return;
        }
        let workspace = std::env::temp_dir().join(format!("eix-netns-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&workspace);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for _ in 0..2 {
                let _ = listener.accept();
            }
        });
        // An isolated net namespace keeps only a down loopback interface, so the
        // connect fails at once instead of waiting for a host timeout.
        let probe = format!(
            "import socket\n\
             s = socket.socket(); s.settimeout(3)\n\
             try:\n    s.connect(('127.0.0.1', {port})); print('CONNECTED')\n\
             except Exception:\n    print('BLOCKED')\n"
        );
        let run = |network: bool| -> String {
            let args = bwrap_args(&workspace, &workspace, network, &[], &[], &[]);
            match std::process::Command::new("bwrap")
                .args(&args)
                .arg("--")
                .arg("python3")
                .arg("-c")
                .arg(&probe)
                .output()
            {
                Ok(out) if out.status.success() => {
                    String::from_utf8_lossy(&out.stdout).trim().to_string()
                }
                // bwrap present but unusable here, or no python3 inside it.
                _ => "SKIP".to_string(),
            }
        };
        let open = run(true);
        let closed = run(false);
        let _ = std::fs::remove_dir_all(&workspace);
        if open == "SKIP" || closed == "SKIP" {
            return;
        }
        assert_eq!(open, "CONNECTED", "an attached network reaches the port");
        assert_eq!(closed, "BLOCKED", "the closed jail cannot reach the port");
    }

    #[test]
    fn extra_writable_roots_are_bound() {
        let _ = std::fs::create_dir_all("/tmp/eix-sandbox-test-root");
        let root = PathBuf::from("/tmp/eix-sandbox-test-root");
        let args = text(&bwrap_args(
            Path::new("/w"),
            Path::new("/w"),
            true,
            &[],
            std::slice::from_ref(&root),
            &[],
        ));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--bind", "/tmp/eix-sandbox-test-root"]),
            "{args:?}"
        );
    }

    // `bwrap` only exists on Unix, and this exercises its argv on a path with
    // a `.git` child; there is no Windows backend to migrate it to.
    #[cfg(unix)]
    #[test]
    fn protected_paths_are_rebound_read_only_after_the_workspace() {
        let workspace = PathBuf::from("/tmp/eix-sandbox-protected-test");
        let git = workspace.join(".git");
        let _ = std::fs::create_dir_all(&git);
        let args = text(&bwrap_args(
            &workspace,
            &workspace,
            true,
            &[],
            &[],
            std::slice::from_ref(&git),
        ));
        let workspace_bind = args
            .windows(2)
            .position(|pair| pair == ["--bind", "/tmp/eix-sandbox-protected-test"])
            .expect("workspace bind");
        let protected = args
            .windows(2)
            .position(|pair| pair == ["--ro-bind", "/tmp/eix-sandbox-protected-test/.git"])
            .expect("protected read-only bind");
        assert!(
            protected > workspace_bind,
            "the later mount must win: {args:?}"
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn missing_protected_paths_are_masked() {
        let workspace =
            std::env::temp_dir().join(format!("eix-sandbox-missing-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&workspace);
        let missing_dir = workspace.join(".git");
        let missing_file = workspace.join(".env");
        let invocation = bwrap_invocation(
            &workspace,
            &workspace,
            true,
            &[],
            &[],
            &[missing_dir.clone(), missing_file.clone()],
            &[],
        );
        let args = text(&invocation.args);
        assert!(
            args.windows(3)
                .any(|win| { win[0] == "--perms" && win[1] == "000" && win[2] == "--tmpfs" })
                && args
                    .windows(2)
                    .any(|pair| { pair == ["--tmpfs", missing_dir.to_str().unwrap()] }),
            "missing protected directory must be masked: {args:?}"
        );
        assert!(
            args.windows(3).any(|win| {
                win[0] == "--ro-bind"
                    && win[1] == "/dev/null"
                    && win[2] == missing_file.to_str().unwrap()
            }),
            "missing protected file must be masked: {args:?}"
        );
        assert!(invocation
            .synthetic
            .contains(&SyntheticTarget::Directory(missing_dir)));
        assert!(invocation
            .synthetic
            .contains(&SyntheticTarget::File(missing_file)));
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[cfg(unix)]
    #[test]
    fn protected_symlinks_mask_their_targets() {
        let workspace =
            std::env::temp_dir().join(format!("eix-sandbox-symlink-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&workspace);
        let target = workspace.join("real");
        std::fs::create_dir_all(&target).unwrap();
        let link = workspace.join(".git");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let args = text(&bwrap_args(
            &workspace,
            &workspace,
            true,
            &[],
            &[],
            std::slice::from_ref(&link),
        ));
        let canonical = std::fs::canonicalize(&target).unwrap();
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--tmpfs", canonical.to_str().unwrap()]),
            "symlink target must be masked: {args:?}"
        );
        assert!(
            !args.iter().any(|arg| arg.ends_with("/.git")),
            "bwrap must not try to mount on the symlink itself: {args:?}"
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn deny_globs_mask_files_directories_and_symlink_targets() {
        let workspace =
            std::env::temp_dir().join(format!("eix-sandbox-deny-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&workspace);
        std::fs::create_dir_all(workspace.join("sub")).unwrap();
        std::fs::create_dir_all(workspace.join("private")).unwrap();
        std::fs::write(workspace.join("secret.env"), "token").unwrap();
        std::fs::write(workspace.join("sub/key.pem"), "key").unwrap();
        std::fs::write(workspace.join("private/data"), "hidden").unwrap();
        let real = workspace.join("real-secret");
        std::fs::write(&real, "hidden").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, workspace.join("alias")).unwrap();

        let patterns = vec![
            "*.env".to_string(),
            "**/*.pem".to_string(),
            "private".to_string(),
            "alias".to_string(),
            "missing.token".to_string(),
        ];
        let args = text(&bwrap_args_with_deny(
            &workspace,
            &workspace,
            true,
            &[],
            &[],
            &[],
            &patterns,
        ));
        assert!(
            args.windows(3).any(|win| {
                win[0] == "--ro-bind"
                    && win[1] == "/dev/null"
                    && win[2] == workspace.join("secret.env").to_str().unwrap()
            }),
            "{args:?}"
        );
        assert!(
            args.windows(3).any(|win| {
                win[0] == "--ro-bind"
                    && win[1] == "/dev/null"
                    && win[2] == workspace.join("sub/key.pem").to_str().unwrap()
            }),
            "{args:?}"
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--tmpfs", workspace.join("private").to_str().unwrap()]),
            "{args:?}"
        );
        #[cfg(unix)]
        {
            let real_canonical = std::fs::canonicalize(&real).unwrap();
            assert!(
                args.windows(3).any(|win| {
                    win[0] == "--ro-bind"
                        && win[1] == "/dev/null"
                        && win[2] == real_canonical.to_str().unwrap()
                }),
                "symlink target must also be masked: {args:?}"
            );
        }
        // Missing literal deny paths get a temporary placeholder so the
        // command cannot create and then read the denied path.
        let invocation = bwrap_invocation(&workspace, &workspace, true, &[], &[], &[], &patterns);
        assert_eq!(
            invocation.synthetic,
            vec![SyntheticTarget::File(workspace.join("missing.token"))]
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// The argv order the daemon has always passed to `bwrap`, frozen as a
    /// literal. Extracting the flags into constants must not reshuffle them:
    /// mount order is load-bearing (the workspace bind has to come before the
    /// protected re-binds, and the network flag before the binds).
    #[test]
    fn the_flag_sequence_matches_the_baseline() {
        let args = text(&bwrap_args_with_home(
            None,
            Path::new("/w"),
            Path::new("/w"),
            false,
            &[],
            &[],
            &[],
        ));
        let mut expected: Vec<String> = [
            BWRAP_PROLOGUE
                .iter()
                .map(|flag| flag.to_string())
                .collect::<Vec<_>>(),
            READ_ONLY_PATHS
                .iter()
                .flat_map(|path| [FLAG_RO_BIND_TRY, *path, path])
                .map(str::to_string)
                .collect(),
            vec![FLAG_UNSHARE_NET.to_string()],
            vec![FLAG_BIND.to_string(), "/w".to_string(), "/w".to_string()],
            vec![FLAG_CHDIR.to_string(), "/w".to_string()],
            vec![
                FLAG_SETENV.to_string(),
                "TMPDIR".to_string(),
                SANDBOX_TMP.to_string(),
            ],
            vec![
                FLAG_SETENV.to_string(),
                "HOME".to_string(),
                SANDBOX_TMP.to_string(),
            ],
            seccomp_filter()
                .map(|_| vec![FLAG_SECCOMP.to_string(), SECCOMP_FD.to_string()])
                .unwrap_or_default(),
        ]
        .concat();
        assert_eq!(args, expected);

        // With the network attached the only change is that one flag.
        let open = text(&bwrap_args_with_home(
            None,
            Path::new("/w"),
            Path::new("/w"),
            true,
            &[],
            &[],
            &[],
        ));
        expected.retain(|arg| arg != FLAG_UNSHARE_NET);
        assert_eq!(open, expected);
    }

    #[test]
    fn the_seccomp_filter_blocks_io_uring_and_vsock_and_sets_no_new_privs() {
        if !bwrap_available() || seccomp_filter().is_none() {
            return;
        }
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let workspace =
            std::env::temp_dir().join(format!("eix-sandbox-seccomp-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&workspace);
        let plan = plan(&workspace, &workspace, true, &[], &[], &[]).expect("plan");
        let pipe = InheritPipe::with_bytes(&seccomp_filter().unwrap()).unwrap();
        let source = pipe.raw_fd();
        let mut command = std::process::Command::new(&plan.program);
        command.args(&plan.args).arg("--").arg("/bin/sh").arg("-c");
        command.arg(
            r#"python3 -c 'import ctypes, socket; libc=ctypes.CDLL(None, use_errno=True); r=libc.syscall(425,0,0,0); e1=ctypes.get_errno() if r<0 else 0; ctypes.set_errno(0); r2=libc.socket(40, socket.SOCK_STREAM, 0); e2=ctypes.get_errno() if r2<0 else 0; ctypes.set_errno(0); r3=libc.socket(socket.AF_INET, socket.SOCK_STREAM, 0); e3=ctypes.get_errno() if r3<0 else 0; s=open("/proc/self/status").read(); nnp=[l for l in s.splitlines() if l.startswith("NoNewPrivs:")]; print(e1,e2,e3,nnp)'"#,
        );
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: the hook only calls async-signal-safe dup2/fcntl.
            unsafe {
                command.pre_exec(move || inherit_as(source, SECCOMP_FD));
            }
        }
        let output = command.output().expect("run seccomp probe");
        let _ = std::fs::remove_dir_all(&workspace);
        assert!(
            output.status.success(),
            "seccomp probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let first_line = stdout.lines().next().unwrap_or("");
        let parts: Vec<&str> = first_line.splitn(4, ' ').collect();
        assert_eq!(
            parts.first().copied(),
            Some("1"),
            "io_uring must return EPERM: {stdout}"
        );
        assert_eq!(
            parts.get(1).copied(),
            Some("1"),
            "AF_VSOCK must return EPERM: {stdout}"
        );
        assert_eq!(
            parts.get(2).copied(),
            Some("0"),
            "AF_INET must still work: {stdout}"
        );
        assert!(
            stdout.contains("NoNewPrivs:") && stdout.contains('1'),
            "seccomp must run with no_new_privs: {stdout}"
        );
    }

    /// Windows has no file-system or network confinement, whatever else it can
    /// do, so the capability record must never claim it.
    // The assertions below are the point: they pin a constant to false.
    #[allow(clippy::assertions_on_constants)]
    #[test]
    fn the_windows_backend_claims_no_isolation() {
        assert!(!WINDOWS_CAPABILITIES.fs_isolation);
        assert!(!WINDOWS_CAPABILITIES.net_isolation);
        // Linux/macOS claim both today; keep that from silently regressing.
        if cfg!(unix) {
            assert!(capabilities().fs_isolation);
            assert!(capabilities().net_isolation);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_reports_itself_unavailable_with_a_reason() {
        assert!(!available());
        assert!(unavailable_reason().contains("Windows"));
        let plan = plan(Path::new("C:\\w"), Path::new("C:\\w"), false, &[], &[], &[]);
        assert!(plan.is_err(), "no backend may be offered on Windows");
    }
}
