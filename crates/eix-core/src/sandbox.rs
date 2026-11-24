//! Optional bubblewrap isolation for `exec_command`.
//!
//! The sandbox keeps the host read-only and exposes only the session workspace
//! as writable, so a command cannot touch files outside it even when it ignores
//! the path checks used by the file tools. Detection and argument building live
//! here so the daemon and `eix doctor` agree on what is available.

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Host paths mounted read-only inside the sandbox. Missing paths are skipped
/// (`--ro-bind-try`), which keeps this portable across distro layouts.
const READ_ONLY_PATHS: &[&str] = &[
    "/bin", "/etc", "/lib", "/lib32", "/lib64", "/opt", "/run", "/sbin", "/usr", "/var",
];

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
    if bwrap_available() {
        "bubblewrap available"
    } else if cfg!(target_os = "macos") {
        "unsupported on macOS (bubblewrap is Linux-only)"
    } else {
        "bubblewrap missing"
    }
}

/// Why `SandboxMode::Required` cannot start a sandboxed command.
pub fn unavailable_reason() -> &'static str {
    if cfg!(target_os = "macos") {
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
    let mut args: Vec<OsString> = [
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
        "/tmp",
    ]
    .iter()
    .map(OsString::from)
    .collect();

    for path in READ_ONLY_PATHS {
        args.push("--ro-bind-try".into());
        args.push((*path).into());
        args.push((*path).into());
    }
    let home = home_dir();
    for path in read_paths {
        if path.exists() {
            args.push("--ro-bind-try".into());
            args.push(path.as_os_str().to_owned());
            args.push(path.as_os_str().to_owned());
        }
    }
    // Tool caches are often mounted read-only (`~/.cache`), but Go, npm and
    // friends abort when they cannot open their build cache for writing. Give
    // them a persistent writable cache below the eix data cache instead of
    // forcing the agent to discover `GOCACHE=...` through trial and error.
    if let Some(cache) = home
        .as_ref()
        .map(|home| home.join(".cache/eix/sandbox"))
        .filter(|cache| std::fs::create_dir_all(cache).is_ok())
    {
        args.push("--bind".into());
        args.push(cache.as_os_str().to_owned());
        args.push(cache.as_os_str().to_owned());
        args.push("--setenv".into());
        args.push("XDG_CACHE_HOME".into());
        args.push(cache.as_os_str().to_owned());
        args.push("--setenv".into());
        args.push("GOCACHE".into());
        args.push(cache.join("go-build").into_os_string());
    }
    if !network {
        args.push("--unshare-net".into());
    }

    // Extra writable roots are bound before the workspace. The workspace bind
    // comes last so it stays writable even when it sits under a read-only path.
    for path in writable_roots {
        if path.exists() {
            args.push("--bind".into());
            args.push(path.as_os_str().to_owned());
            args.push(path.as_os_str().to_owned());
        }
    }
    args.push("--bind".into());
    args.push(workspace.as_os_str().to_owned());
    args.push(workspace.as_os_str().to_owned());
    // Protected paths are re-bound read-only *after* the writable workspace so
    // the more specific mount wins: a command can still read `.git`, but a
    // rewrite of its contents fails instead of silently corrupting the repo.
    for path in protected {
        if path.exists() {
            args.push("--ro-bind".into());
            args.push(path.as_os_str().to_owned());
            args.push(path.as_os_str().to_owned());
        }
    }
    args.push("--chdir".into());
    args.push(chdir.as_os_str().to_owned());
    args.push("--setenv".into());
    args.push("TMPDIR".into());
    args.push("/tmp".into());
    // Keep the real HOME when any read cache lives below it so cargo/rustup
    // find their caches; otherwise point HOME at the sandbox scratch dir.
    let has_home_read_path = home.as_ref().is_some_and(|home| {
        read_paths
            .iter()
            .any(|path| path == home || path.starts_with(home))
    });
    if let Some(home) = home.as_ref().filter(|_| has_home_read_path) {
        args.push("--setenv".into());
        args.push("HOME".into());
        args.push(home.as_os_str().to_owned());
    } else {
        args.push("--setenv".into());
        args.push("HOME".into());
        args.push("/tmp".into());
    }
    args
}

/// Run a trivial command through the same `bwrap` invocation the daemon uses.
///
/// `bwrap_available()` only proves the binary exists; user namespaces can still
/// be disabled or the mounts can fail. `eix sandbox check` reports this probe
/// separately so a green "available" line is not mistaken for a working jail.
pub fn probe(workspace: &Path) -> Result<(), String> {
    if !bwrap_available() {
        return Err(unavailable_reason().to_string());
    }
    let args = bwrap_args(workspace, workspace, false, &[], &[], &[]);
    let output = std::process::Command::new("bwrap")
        .args(&args)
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
}
