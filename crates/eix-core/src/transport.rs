//! Cross-platform local IPC for the daemon and its frontends.
//!
//! On Unix the transport is a Unix domain socket, which is protected by
//! filesystem permissions (`0600`). On Windows it is a named pipe; there is no
//! equivalent of a socket file's mode bits, so access is governed by the pipe's
//! DACL, which by default admits the creating user and administrators only.
//! Do not read the Unix permission check as "the same guarantee on Windows":
//! a Windows sandbox or service running as another principal would be admitted
//! by that DACL, which is exactly why the daemon keeps its own token check on
//! the TCP path instead.
//!
//! Both implementations sit on `tokio` and hand back plain
//! `AsyncRead + AsyncWrite` streams, so handshake and framing stay
//! platform-independent.

use std::io;
#[cfg(unix)]
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::protocol::Endpoint;

/// Client-side primitives every frontend shares: connect, resolve the
/// endpoint, and launch `eixd` when it is not running.
pub mod frontend;

/// A connected transport stream: readable, writable, and object-safe so the
/// daemon can keep one type for every backend.
pub trait Conn: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> Conn for T {}

/// A boxed [`Conn`], the type [`bind`] hands to each accepted connection and
/// [`connect`] returns to a client.
pub type Stream = Box<dyn Conn>;

/// How long a Windows client retries a pipe that exists but is not yet
/// accepting, and how long an unready daemon is waited for.
pub const PIPE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The pipe's base name for one installation identity.
///
/// Hashing keeps the name inside the 256-character limit and free of path
/// separators, while staying stable across runs: the same data directory yields
/// the same pipe, and two users with different data directories cannot collide.
pub fn pipe_name(identity: &str) -> String {
    let digest = Sha256::digest(identity.as_bytes());
    let hex = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!(r"\\.\pipe\eix-{hex}")
}

/// A listening transport.
pub enum Listener {
    #[cfg(unix)]
    Unix(tokio::net::UnixListener),
    Tcp(tokio::net::TcpListener),
    #[cfg(windows)]
    Pipe(PipeListener),
}

impl Listener {
    /// Accept one connection.
    ///
    /// `&mut self` rather than `&self`: a Windows named pipe serves one client
    /// per instance, so accepting has to install the next instance.
    pub async fn accept(&mut self) -> io::Result<Stream> {
        match self {
            #[cfg(unix)]
            Listener::Unix(listener) => {
                let (stream, _) = listener.accept().await?;
                Ok(Box::new(stream))
            }
            Listener::Tcp(listener) => {
                let (stream, _) = listener.accept().await?;
                Ok(Box::new(stream))
            }
            #[cfg(windows)]
            Listener::Pipe(listener) => listener.accept().await,
        }
    }

    /// A display string for logs, e.g. the socket path or `tcp://addr`.
    pub fn local_address(&self) -> String {
        match self {
            #[cfg(unix)]
            Listener::Unix(listener) => listener
                .local_addr()
                .map(|addr| {
                    addr.as_pathname()
                        .map_or_else(String::new, |path| path.display().to_string())
                })
                .unwrap_or_default(),
            Listener::Tcp(listener) => listener
                .local_addr()
                .map(|addr| format!("tcp://{addr}"))
                .unwrap_or_default(),
            #[cfg(windows)]
            Listener::Pipe(listener) => listener.name.clone(),
        }
    }
}

/// Bind the endpoint's local address.
pub async fn bind(endpoint: &Endpoint) -> Result<Listener> {
    match endpoint {
        Endpoint::Tcp { addr, .. } => {
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("cannot bind tcp {addr}"))?;
            Ok(Listener::Tcp(listener))
        }
        #[cfg(unix)]
        Endpoint::Unix(path) => {
            prepare_unix_socket(path)?;
            let listener = tokio::net::UnixListener::bind(path)
                .with_context(|| format!("cannot bind {}", path.display()))?;
            Ok(Listener::Unix(listener))
        }
        // A Windows peer cannot serve a socket-file endpoint; the local
        // transport there is a named pipe, so this is a configuration error
        // rather than something to fall back from.
        #[cfg(not(unix))]
        Endpoint::Unix(path) => {
            anyhow::bail!(
                "cannot bind {}: a socket file needs a Unix host",
                path.display()
            )
        }
        #[cfg(windows)]
        Endpoint::Pipe(name) => Ok(Listener::Pipe(PipeListener::bind(name)?)),
    }
}

/// Connect to the endpoint, retrying a named pipe until the daemon is ready.
pub async fn connect(endpoint: &Endpoint) -> Result<Stream> {
    match endpoint {
        Endpoint::Tcp { addr, .. } => {
            let stream = tokio::net::TcpStream::connect(addr)
                .await
                .with_context(|| format!("cannot connect to tcp {addr}"))?;
            Ok(Box::new(stream))
        }
        #[cfg(unix)]
        Endpoint::Unix(path) => {
            let stream = tokio::net::UnixStream::connect(path)
                .await
                .with_context(|| format!("cannot connect to {}", path.display()))?;
            Ok(Box::new(stream))
        }
        #[cfg(not(unix))]
        Endpoint::Unix(path) => anyhow::bail!(
            "cannot connect to {}: a socket file needs a Unix host",
            path.display()
        ),
        #[cfg(windows)]
        Endpoint::Pipe(name) => connect_pipe(name).await,
    }
}

/// Remove a stale Unix socket so a daemon that died without cleaning up can be
/// replaced. Only a socket is removed; anything else at the path is left alone
/// for the bind error to report.
#[cfg(unix)]
fn prepare_unix_socket(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;

    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            std::fs::remove_file(path)?;
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(windows)]
pub struct PipeListener {
    name: String,
    server: tokio::net::windows::named_pipe::NamedPipeServer,
}

#[cfg(windows)]
impl PipeListener {
    fn bind(name: &str) -> io::Result<Self> {
        use tokio::net::windows::named_pipe::ServerOptions;
        // `first_pipe_instance` fails when another daemon already owns the
        // name, which is the "already running" signal the caller wants.
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(name)?;
        Ok(Self {
            name: name.to_string(),
            server,
        })
    }

    async fn accept(&mut self) -> io::Result<Stream> {
        use tokio::net::windows::named_pipe::ServerOptions;
        self.server.connect().await?;
        // Only the first instance may claim the name; the replacement that
        // serves the next client is an ordinary one.
        let next = ServerOptions::new().create(&self.name)?;
        let connected = std::mem::replace(&mut self.server, next);
        Ok(Box::new(connected))
    }
}

/// Open a named pipe, retrying until the daemon is ready or the timeout passes.
#[cfg(windows)]
async fn connect_pipe(name: &str) -> Result<Stream> {
    use tokio::net::windows::named_pipe::ClientOptions;
    let deadline = tokio::time::Instant::now() + PIPE_CONNECT_TIMEOUT;
    loop {
        match ClientOptions::new().open(name) {
            Ok(client) => return Ok(Box::new(client)),
            // `ERROR_PIPE_BUSY` and a missing instance are both transient
            // while the daemon starts; anything else is reported at the
            // deadline with the error that kept recurring.
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("cannot connect to pipe {name} within {PIPE_CONNECT_TIMEOUT:?}")
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pipe_name_is_stable_short_and_distinct_per_identity() {
        let a = pipe_name("/home/me/.local/share/eix");
        let b = pipe_name("/home/me/.local/share/eix");
        let c = pipe_name("/home/other/.local/share/eix");
        assert_eq!(a, b, "the same identity must yield the same pipe");
        assert_ne!(a, c, "two users must not share a pipe");
        assert!(a.starts_with(r"\\.\pipe\eix-"), "{a}");
        // 8 bytes rendered as hex; the daemon and a client must agree exactly.
        assert_eq!(a.rsplit('-').next().unwrap().len(), 16, "{a}");
        assert!(a.len() < 64, "stays far below the 256-char pipe limit: {a}");
        assert!(
            !a.contains('/') && !a.contains('\\') || a.starts_with(r"\\.\pipe\"),
            "no path separators beyond the fixed prefix: {a}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_unix_round_trip_goes_through_the_transport_api() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = std::env::temp_dir().join(format!("eix-transport-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("eix.sock");
        let _ = std::fs::remove_file(&path);

        let mut listener = bind(&Endpoint::Unix(path.clone()))
            .await
            .expect("bind through the transport");
        let endpoint = Endpoint::Unix(path.clone());
        let accept = tokio::spawn(async move {
            let stream = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read");
            line.trim().to_string()
        });
        let mut client = connect(&endpoint)
            .await
            .expect("connect through the transport");
        client.write_all(b"hello\n").await.expect("write");
        client.flush().await.expect("flush");
        assert_eq!(accept.await.expect("join"), "hello");

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stale_socket_file_is_replaced_but_a_foreign_file_is_kept() {
        let dir = std::env::temp_dir().join(format!("eix-transport-stale-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("eix.sock");

        // A leftover socket from a daemon that died must not block a rebind.
        let _ = std::fs::remove_file(&path);
        let stale = tokio::net::UnixListener::bind(&path).expect("stale socket");
        drop(stale);
        bind(&Endpoint::Unix(path.clone()))
            .await
            .expect("rebind over the stale socket");

        // A plain file at the socket path is not ours to delete.
        let foreign = dir.join("eix.sock");
        let _ = std::fs::remove_file(&foreign);
        std::fs::write(&foreign, b"not a socket").expect("write");
        assert!(
            bind(&Endpoint::Unix(foreign.clone())).await.is_err(),
            "binding over a regular file must fail loudly"
        );
        assert_eq!(
            std::fs::read(&foreign).expect("still there"),
            b"not a socket"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Wiring example for the daemon and frontend tasks: bind, connect, and one
    /// line across the pipe. Compiled on Windows only; this Linux checkout
    /// cannot run it, but the code must still type-check there.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_pipe_round_trip_goes_through_the_transport_api() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let name = pipe_name(&format!("eix-transport-{}", std::process::id()));
        let endpoint = Endpoint::Pipe(name);
        let mut listener = bind(&endpoint).await.expect("bind a pipe");
        let accept = tokio::spawn(async move {
            let stream = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read");
            line.trim().to_string()
        });
        let mut client = connect(&endpoint).await.expect("connect to the pipe");
        client.write_all(b"hello\n").await.expect("write");
        client.flush().await.expect("flush");
        assert_eq!(accept.await.expect("join"), "hello");
    }
}
