//! Minimal CLI-side client for the daemon protocol, plus lazy daemon startup.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use eix_core::{Endpoint, Notification, Request, ServerMessage};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
pub type BoxRead = Box<dyn AsyncRead + Unpin + Send>;
pub type BoxWrite = Box<dyn AsyncWrite + Unpin + Send>;

/// How long a freshly spawned daemon gets to accept connections: 200 tries at
/// 25 ms is the same five seconds both frontends used before.
const CONNECT_ATTEMPTS: usize = 200;
const CONNECT_BACKOFF: Duration = Duration::from_millis(25);

/// `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`.
///
/// The daemon must outlive the window that launched it and must not receive the
/// console's Ctrl-C, exactly as `process_group(0)` does on Unix.
pub const WINDOWS_DAEMON_FLAGS: u32 = 0x0000_0008 | 0x0000_0200;

/// The executable name of the daemon next to a frontend.
pub fn daemon_exe_name() -> &'static str {
    if cfg!(windows) {
        "eixd.exe"
    } else {
        "eixd"
    }
}

/// Resolve the daemon program: a sibling of the running frontend first (the
/// layout `cargo build`/`make install` produce), then the `PATH` name.
pub fn daemon_program(current_exe: &Path) -> PathBuf {
    let sibling = current_exe.with_file_name(daemon_exe_name());
    if sibling.exists() {
        sibling
    } else {
        PathBuf::from(daemon_exe_name())
    }
}

/// The argv a launched daemon receives, without executing anything.
pub struct DaemonCommand {
    pub program: PathBuf,
    pub args: Vec<std::ffi::OsString>,
}

/// Build the daemon invocation for `socket` (the installation identity: a
/// socket path on Unix, the seed for the named pipe on Windows).
pub fn daemon_command(
    socket: &Path,
    data_dir: &Path,
    config: Option<&Path>,
    overrides: &[String],
    current_exe: &Path,
) -> DaemonCommand {
    let mut args = vec![
        "--socket".into(),
        socket.as_os_str().to_owned(),
        "--data-dir".into(),
        data_dir.as_os_str().to_owned(),
    ];
    if let Some(config) = config {
        args.push("--config".into());
        args.push(config.as_os_str().to_owned());
    }
    for value in overrides {
        args.push("--set".into());
        args.push(value.into());
    }
    DaemonCommand {
        program: daemon_program(current_exe),
        args,
    }
}

/// Resolve the endpoint a frontend should dial.
///
/// `tcp` wins when set; otherwise a socket path becomes a Unix socket on Unix
/// and a named pipe on Windows (the transport hashes the path, so the daemon
/// and every frontend agree without negotiation).
pub fn resolve_endpoint(
    socket: Option<PathBuf>,
    tcp: Option<String>,
    token: Option<String>,
) -> Endpoint {
    resolve_endpoint_with_default(socket, tcp, token, eix_core::config::socket_path())
}

/// [`resolve_endpoint`] with the default identity injected, so the decision is
/// a pure function a test can pin without reading the environment.
pub fn resolve_endpoint_with_default(
    socket: Option<PathBuf>,
    tcp: Option<String>,
    token: Option<String>,
    default_socket: PathBuf,
) -> Endpoint {
    Endpoint::new(socket.unwrap_or(default_socket), tcp, token)
}

/// Open one transport stream to `endpoint`, whatever the platform's transport.
///
/// This is the single connect path: the CLI client, the TUI's split reader and
/// the desktop window all dial through here.
pub async fn connect_stream(endpoint: &Endpoint) -> Result<(BoxRead, BoxWrite)> {
    let stream = eix_core::transport::connect(endpoint)
        .await
        .with_context(|| format!("cannot connect to {endpoint:?}"))?;
    let (read, write) = tokio::io::split(stream);
    Ok((Box::new(read), Box::new(write)))
}

pub struct Client {
    writer: BoxWrite,
    reader: BufReader<BoxRead>,
    next_id: u64,
    /// Notifications that arrived while waiting for a response.
    pending: VecDeque<Notification>,
}

impl Client {
    pub async fn connect(endpoint: &Endpoint) -> Result<Self> {
        let (read, write) = connect_stream(endpoint).await?;
        let mut client = Self::from_split(read, write);
        if let Some(token) = endpoint.token() {
            let value = client.request("auth", json!({ "token": token })).await?;
            if value["authenticated"] != Value::Bool(true) {
                bail!("daemon rejected the remote token");
            }
        }
        Ok(client)
    }

    fn from_split<R, W>(read: R, write: W) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self {
            writer: Box::new(write),
            reader: BufReader::new(Box::new(read)),
            next_id: 1,
            pending: VecDeque::new(),
        }
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request::new(id, method, params);
        let mut line = serde_json::to_vec(&request)?;
        line.push(b'\n');
        self.writer.write_all(&line).await?;
        self.writer.flush().await?;

        loop {
            match self.read_message().await? {
                ServerMessage::Response(response) if response.id == id => {
                    if let Some(error) = response.error {
                        bail!("{}: {}", error.code, error.message);
                    }
                    return Ok(response.result.unwrap_or(Value::Null));
                }
                ServerMessage::Response(response) => {
                    bail!("unexpected response id {} (waiting for {id})", response.id)
                }
                ServerMessage::Notification(notification) => self.pending.push_back(notification),
            }
        }
    }

    pub async fn next_notification(&mut self) -> Result<Notification> {
        if let Some(notification) = self.pending.pop_front() {
            return Ok(notification);
        }
        match self.read_message().await? {
            ServerMessage::Notification(notification) => Ok(notification),
            ServerMessage::Response(response) => {
                bail!(
                    "unexpected response id {} (no request pending)",
                    response.id
                )
            }
        }
    }

    async fn read_message(&mut self) -> Result<ServerMessage> {
        let mut line = String::new();
        let read = self.reader.read_line(&mut line).await?;
        if read == 0 {
            bail!("daemon closed the connection");
        }
        serde_json::from_str(line.trim_end())
            .with_context(|| format!("invalid message from daemon: {}", line.trim_end()))
    }
}

/// Connect to the daemon, starting `eixd` in the background if needed. TCP
/// endpoints are remote: they are never auto-started here.
pub async fn ensure_daemon(
    endpoint: &Endpoint,
    data_dir: &Path,
    config: Option<&Path>,
) -> Result<Client> {
    ensure_daemon_with_overrides(endpoint, data_dir, config, &[]).await
}

/// [`ensure_daemon`] with `-c key=value` overrides forwarded to a daemon that
/// this process has to start.
pub async fn ensure_daemon_with_overrides(
    endpoint: &Endpoint,
    data_dir: &Path,
    config: Option<&Path>,
    overrides: &[String],
) -> Result<Client> {
    ensure_endpoint_with_overrides(endpoint, data_dir, config, overrides).await?;
    Client::connect(endpoint).await
}

/// Make sure the endpoint is reachable, without opening a protocol client.
pub async fn ensure_endpoint(
    endpoint: &Endpoint,
    data_dir: &Path,
    config: Option<&Path>,
) -> Result<()> {
    ensure_endpoint_with_overrides(endpoint, data_dir, config, &[]).await
}

/// [`ensure_endpoint`] with config overrides for a daemon this process starts.
pub async fn ensure_endpoint_with_overrides(
    endpoint: &Endpoint,
    data_dir: &Path,
    config: Option<&Path>,
    overrides: &[String],
) -> Result<()> {
    match endpoint {
        Endpoint::Unix(socket) => {
            ensure_running(endpoint, socket, data_dir, config, overrides).await
        }
        // A pipe name is hashed from the installation identity, so the daemon
        // is spawned with that same identity: the default path is the one the
        // endpoint was built from.
        #[cfg(windows)]
        Endpoint::Pipe(_) => {
            let identity = eix_core::config::socket_path();
            ensure_running(endpoint, &identity, data_dir, config, overrides).await
        }
        Endpoint::Tcp { .. } => Ok(()),
    }
}

/// Make sure a daemon is listening, without opening a protocol client.
///
/// `socket` is the installation identity handed to a spawned daemon; the
/// connection itself goes through [`connect_stream`], so a Windows named pipe
/// and a Unix socket take the same path.
pub async fn ensure_running(
    endpoint: &Endpoint,
    socket: &Path,
    data_dir: &Path,
    config: Option<&Path>,
    overrides: &[String],
) -> Result<()> {
    if connect_stream(endpoint).await.is_ok() {
        return Ok(());
    }

    spawn_daemon(socket, data_dir, config, overrides)?;

    let target = endpoint_target(endpoint);
    let log = data_dir.join("eixd.log");
    let ready = wait_ready(CONNECT_ATTEMPTS, || async {
        connect_stream(endpoint).await.is_ok()
    })
    .await;
    if ready {
        return Ok(());
    }
    Err(daemon_start_error(&target, &log))
}

/// How the endpoint is named in errors: a path or a pipe, never debug noise.
pub fn endpoint_target(endpoint: &Endpoint) -> String {
    match endpoint {
        Endpoint::Unix(path) => path.display().to_string(),
        Endpoint::Tcp { addr, .. } => format!("tcp {addr}"),
        #[cfg(windows)]
        Endpoint::Pipe(name) => name.clone(),
    }
}

/// Poll `ready` up to `attempts` times, spaced by [`CONNECT_BACKOFF`].
pub async fn wait_ready<F, Fut>(attempts: usize, mut ready: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..attempts {
        tokio::time::sleep(CONNECT_BACKOFF).await;
        if ready().await {
            return true;
        }
    }
    false
}

/// The actionable error a failed launch reports.
///
/// It names the daemon, the endpoint, the daemon log, and the one command that
/// fixes a missing binary on this platform.
pub fn daemon_start_error(target: &str, log: &Path) -> anyhow::Error {
    let hint = if cfg!(windows) {
        "run scripts/build-windows.ps1 to build the daemons, or install the eixd service"
    } else {
        "build the workspace with `cargo build`, or install the eixd service"
    };
    anyhow::anyhow!(
        "eixd did not start at {target} after {} attempts; check {}\n{hint}",
        CONNECT_ATTEMPTS,
        log.display()
    )
}

fn spawn_daemon(
    socket: &Path,
    data_dir: &Path,
    config: Option<&Path>,
    overrides: &[String],
) -> Result<()> {
    fs::create_dir_all(data_dir)
        .with_context(|| format!("cannot create data dir {}", data_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(data_dir, fs::Permissions::from_mode(0o700)).ok();
    }

    let log_path = data_dir.join("eixd.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("cannot open {}", log_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600)).ok();
    }
    let stderr = log.try_clone()?;

    let exe = std::env::current_exe().context("cannot locate the eix executable")?;
    let launch = daemon_command(socket, data_dir, config, overrides, &exe);
    let program = launch.program.clone();

    let mut command = Command::new(&program);
    command
        .args(&launch.args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Keep the daemon alive when the terminal sends SIGINT to the client.
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Detached and in its own group: the daemon outlives the window and
        // does not take the console's Ctrl-C, like `process_group(0)` above.
        command.creation_flags(WINDOWS_DAEMON_FLAGS);
    }

    command.spawn().with_context(|| {
        let hint = if cfg!(windows) {
            "run scripts/build-windows.ps1 to build the daemons, or install the eixd service"
        } else {
            "build the workspace with `cargo build`, or install the eixd service"
        };
        format!("cannot start {}: {hint}", program.display())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No override: the platform's local transport for the default identity.
    #[test]
    fn the_default_endpoint_is_the_platform_local_transport() {
        let default = PathBuf::from("/run/user/1000/eix.sock");
        let endpoint = resolve_endpoint_with_default(None, None, None, default.clone());
        #[cfg(unix)]
        assert_eq!(endpoint, Endpoint::Unix(default));
        #[cfg(windows)]
        assert!(matches!(endpoint, Endpoint::Pipe(_)), "{endpoint:?}");
    }

    /// An explicit `--socket` replaces the default identity.
    #[test]
    fn an_explicit_socket_overrides_the_default() {
        let endpoint = resolve_endpoint_with_default(
            Some(PathBuf::from("/tmp/custom.sock")),
            None,
            None,
            PathBuf::from("/run/eix.sock"),
        );
        #[cfg(unix)]
        assert_eq!(endpoint, Endpoint::Unix(PathBuf::from("/tmp/custom.sock")));
        #[cfg(windows)]
        assert_eq!(
            endpoint,
            Endpoint::Pipe(eix_core::transport::pipe_name("/tmp/custom.sock"))
        );
    }

    /// `--tcp` wins over any local identity.
    #[test]
    fn tcp_wins_over_the_socket_path() {
        let endpoint = resolve_endpoint_with_default(
            Some(PathBuf::from("/tmp/custom.sock")),
            Some("127.0.0.1:7400".into()),
            Some("tok".into()),
            PathBuf::from("/run/eix.sock"),
        );
        assert_eq!(
            endpoint,
            Endpoint::Tcp {
                addr: "127.0.0.1:7400".into(),
                token: Some("tok".into()),
            }
        );
    }

    /// The daemon is launched with the installation identity, the data dir,
    /// the config and the overrides, in that order.
    #[test]
    fn the_daemon_command_carries_every_argument() {
        let cmd = daemon_command(
            Path::new("/run/eix.sock"),
            Path::new("/data/eix"),
            Some(Path::new("/etc/eix.toml")),
            &["model=x".to_string()],
            Path::new("/no-such-dir/eix"),
        );
        let args: Vec<String> = cmd
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "--socket",
                "/run/eix.sock",
                "--data-dir",
                "/data/eix",
                "--config",
                "/etc/eix.toml",
                "--set",
                "model=x",
            ]
        );
        // No sibling next to that path, so the `PATH` name is used.
        assert_eq!(cmd.program, PathBuf::from(daemon_exe_name()));
    }

    /// A sibling daemon next to the frontend is preferred over `PATH`.
    #[test]
    fn a_sibling_daemon_wins_over_path() {
        let dir = std::env::temp_dir().join(format!("eix-sibling-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let daemon = dir.join(daemon_exe_name());
        std::fs::write(&daemon, b"").expect("touch daemon");
        let cmd = daemon_command(
            Path::new("/run/eix.sock"),
            Path::new("/data"),
            None,
            &[],
            &dir.join("eix"),
        );
        assert_eq!(cmd.program, daemon);
        assert_eq!(
            cmd.args.len(),
            4,
            "socket plus data dir, no config or overrides"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The Windows launch flags are the two the daemon needs: detached, and in
    /// its own process group so the console's Ctrl-C does not reach it.
    #[test]
    fn windows_daemon_flags_detach_and_isolate_the_group() {
        assert_eq!(WINDOWS_DAEMON_FLAGS, 0x0000_0208);
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        assert_eq!(WINDOWS_DAEMON_FLAGS & DETACHED_PROCESS, DETACHED_PROCESS);
        assert_eq!(
            WINDOWS_DAEMON_FLAGS & CREATE_NEW_PROCESS_GROUP,
            CREATE_NEW_PROCESS_GROUP
        );
    }

    /// A never-ready connector exhausts the budget and reports the daemon, the
    /// endpoint, the log and the platform's fix.
    #[tokio::test]
    async fn a_daemon_that_never_answers_reports_an_actionable_error() {
        let attempts = std::cell::Cell::new(0);
        let ready = wait_ready(3, || async {
            attempts.set(attempts.get() + 1);
            false
        })
        .await;
        assert!(!ready);
        assert_eq!(attempts.get(), 3, "every attempt is used");

        let error = daemon_start_error("/run/eix.sock", Path::new("/data/eix/eixd.log"));
        let text = format!("{error:#}");
        assert!(text.contains("eixd"), "{text}");
        assert!(text.contains("/run/eix.sock"), "{text}");
        assert!(text.contains("/data/eix/eixd.log"), "{text}");
        assert!(text.contains(&CONNECT_ATTEMPTS.to_string()), "{text}");
        #[cfg(windows)]
        assert!(text.contains("scripts/build-windows.ps1"), "{text}");
        #[cfg(not(windows))]
        assert!(text.contains("cargo build"), "{text}");
    }
}
