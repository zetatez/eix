//! Windows-only daemon lifecycle: `sc.exe` service install/uninstall and a
//! console-close hook.
//!
//! `tokio::signal::ctrl_c()` covers Ctrl-C. Closing the console window, logging
//! off or shutting the machine down raise a different event that Tokio does not
//! expose, so a handler flips a flag and the accept loop polls it, which keeps
//! the normal shutdown path (kill children, flush state) in charge.
//!
//! Nothing here needs a new crate: `sc.exe` is invoked as a subprocess and the
//! one kernel32 entry point is declared inline. The argument builders are pure
//! so their shape is tested on any host.

use std::path::Path;

use anyhow::{bail, Result};

/// The service name registered with the Service Control Manager.
pub const SERVICE_NAME: &str = "eixd";

/// Arguments for `sc.exe create`, in the order `sc` expects.
///
/// `sc` requires a space after each `=`, and the binary path must be quoted
/// because a Windows install path routinely contains spaces.
pub fn install_args(exe: &Path) -> Vec<String> {
    vec![
        "create".to_string(),
        SERVICE_NAME.to_string(),
        "binPath=".to_string(),
        format!("\"{}\"", exe.display()),
        "start=".to_string(),
        "auto".to_string(),
        "DisplayName=".to_string(),
        "eix daemon".to_string(),
    ]
}

/// Arguments for `sc.exe delete`.
pub fn uninstall_args() -> Vec<String> {
    vec!["delete".to_string(), SERVICE_NAME.to_string()]
}

/// Install or update the service, then start it.
///
/// `sc` reports failures as exit codes with prose on stdout, so the error path
/// folds both streams into the message and names the privilege it needs.
#[cfg(windows)]
pub fn install(exe: &Path) -> Result<()> {
    run_sc(&install_args(exe))?;
    // `create` fails with 1073 when the service already exists; that is an
    // upgrade, so reconfigure instead of erroring.
    let _ = run_sc(&[
        "config".to_string(),
        SERVICE_NAME.to_string(),
        "binPath=".to_string(),
        format!("\"{}\"", exe.display()),
    ]);
    run_sc(&["start".to_string(), SERVICE_NAME.to_string()])?;
    Ok(())
}

#[cfg(windows)]
pub fn uninstall() -> Result<()> {
    // Stop first: `delete` marks the service for removal but a running one
    // keeps executing until it exits on its own.
    let _ = run_sc(&["stop".to_string(), SERVICE_NAME.to_string()]);
    run_sc(&uninstall_args())?;
    Ok(())
}

#[cfg(windows)]
fn run_sc(args: &[String]) -> Result<()> {
    let output = std::process::Command::new("sc.exe")
        .args(args)
        .output()
        .map_err(|err| anyhow::anyhow!("cannot run sc.exe: {err}"))?;
    if output.status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let detail = [detail, stderr]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    bail!(
        "sc {} failed ({}). Installing a service needs an elevated shell \
         (Run as administrator): {detail}",
        args.first().map(String::as_str).unwrap_or_default(),
        output.status,
    )
}

/// Nothing to install off Windows; the caller reports that instead of guessing.
#[cfg(not(windows))]
pub fn install(_exe: &Path) -> Result<()> {
    bail!("--install-service is Windows-only; use your init system or a user unit")
}

#[cfg(not(windows))]
pub fn uninstall() -> Result<()> {
    bail!("--uninstall-service is Windows-only; use your init system or a user unit")
}

/// Resolves once the console asks the daemon to stop.
///
/// Never resolves off Windows, so the accept loop keeps one `select!` shape.
pub async fn shutdown_requested() {
    #[cfg(windows)]
    {
        loop {
            if console::requested() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
    #[cfg(not(windows))]
    std::future::pending::<()>().await
}

/// Register the console hook. Off Windows this does nothing.
pub fn install_console_hook() {
    #[cfg(windows)]
    console::install();
}

#[cfg(windows)]
mod console {
    use std::sync::atomic::{AtomicBool, Ordering};

    type Bool = i32;

    // Only the events Tokio does not already report. Ctrl-C and Ctrl-Break are
    // left unclaimed so `ctrl_c()` still drives the normal path.
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_LOGOFF_EVENT: u32 = 5;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;

    static REQUESTED: AtomicBool = AtomicBool::new(false);

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> Bool>,
            add: Bool,
        ) -> Bool;
    }

    unsafe extern "system" fn handler(event: u32) -> Bool {
        match event {
            CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => {
                REQUESTED.store(true, Ordering::SeqCst);
                // Claim the event: the daemon wants the time to stop its
                // children instead of being killed mid-write.
                1
            }
            _ => 0,
        }
    }

    pub(super) fn install() {
        // SAFETY: the handler has the documented signature and lives forever.
        unsafe {
            SetConsoleCtrlHandler(Some(handler), 1);
        }
    }

    pub(super) fn requested() -> bool {
        REQUESTED.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_install_command_quotes_the_exe_and_sets_auto_start() {
        let args = install_args(Path::new(r"C:\Program Files\eix\eixd.exe"));
        assert_eq!(args[0], "create");
        assert_eq!(args[1], SERVICE_NAME);
        // `sc` needs a bare `key=` token followed by the value.
        let bin = args
            .iter()
            .position(|arg| arg == "binPath=")
            .expect("binPath");
        assert_eq!(args[bin + 1], r#""C:\Program Files\eix\eixd.exe""#);
        let start = args.iter().position(|arg| arg == "start=").expect("start");
        assert_eq!(args[start + 1], "auto");
    }

    #[test]
    fn the_uninstall_command_names_the_service() {
        assert_eq!(
            uninstall_args(),
            vec!["delete".to_string(), SERVICE_NAME.to_string()]
        );
    }

    /// Off Windows the flags must explain themselves rather than fail obscurely.
    #[cfg(not(windows))]
    #[test]
    fn service_flags_are_rejected_off_windows_with_a_reason() {
        let error = install(Path::new("/usr/bin/eixd"))
            .expect_err("no service manager here")
            .to_string();
        assert!(error.contains("Windows-only"), "{error}");
        assert!(uninstall().is_err());
    }
}
