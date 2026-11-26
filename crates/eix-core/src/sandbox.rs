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
    Ok(SandboxPlan {
        program: BWRAP.into(),
        args: bwrap_args(
            workspace,
            chdir,
            network,
            read_paths,
            writable_roots,
            protected,
        ),
        env: Vec::new(),
        capabilities: capabilities(),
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
/// mount wins; missing paths are skipped.
pub fn bwrap_args(
    workspace: &Path,
    chdir: &Path,
    network: bool,
    read_paths: &[PathBuf],
    writable_roots: &[PathBuf],
    protected: &[PathBuf],
) -> Vec<OsString> {
    bwrap_args_with_home(
        home_dir().as_deref(),
        workspace,
        chdir,
        network,
        read_paths,
        writable_roots,
        protected,
    )
}

/// [`bwrap_args`] with the home directory supplied.
///
/// `None` means "no home": the build cache is not mounted and `HOME` points at
/// the sandbox scratch directory. Tests pass an explicit value so the argv does
/// not depend on the machine running them.
fn bwrap_args_with_home(
    home: Option<&Path>,
    workspace: &Path,
    chdir: &Path,
    network: bool,
    read_paths: &[PathBuf],
    writable_roots: &[PathBuf],
    protected: &[PathBuf],
) -> Vec<OsString> {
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
    // Protected paths are re-bound read-only *after* the writable workspace so
    // the more specific mount wins: a command can still read `.git`, but a
    // rewrite of its contents fails instead of silently corrupting the repo.
    for path in protected {
        if path.exists() {
            args.push(FLAG_RO_BIND.into());
            args.push(path.as_os_str().to_owned());
            args.push(path.as_os_str().to_owned());
        }
    }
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
    args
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
    let output = std::process::Command::new(&plan.program)
        .args(&plan.args)
        .arg("--")
        .arg("/bin/sh")
        .arg("-c")
        .arg("printf eix-sandbox-ok")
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
    fn missing_protected_paths_are_skipped() {
        let args = text(&bwrap_args(
            Path::new("/w"),
            Path::new("/w"),
            true,
            &[],
            &[],
            std::slice::from_ref(&PathBuf::from("/w/does-not-exist")),
        ));
        assert!(
            !args.iter().any(|arg| arg == "/w/does-not-exist"),
            "{args:?}"
        );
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
