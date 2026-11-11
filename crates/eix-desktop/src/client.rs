//! Socket client for `eixd`.
//!
//! The desktop window must keep reading notifications while it sends requests,
//! so the connection is split into a writer task and a reader task. Responses
//! are routed back to the caller by request id; notifications are forwarded to
//! the UI loop. This mirrors the TUI's transport, but lives in its own crate so
//! the desktop frontend never depends on TUI internals.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use eix_core::{Endpoint, Notification, Request, Response, ServerMessage};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::{mpsc, oneshot};

type BoxRead = Box<dyn AsyncRead + Unpin + Send>;
type BoxWrite = Box<dyn AsyncWrite + Unpin + Send>;

#[derive(Debug)]
pub enum NetEvent {
    Notification(Notification),
    Closed(String),
}

/// Cheap-to-clone request handle. All clones share one socket.
#[derive(Clone)]
pub struct Requester {
    out: mpsc::UnboundedSender<Vec<u8>>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Response>>>>,
    next_id: Arc<AtomicU64>,
}

impl Requester {
    pub async fn connect(endpoint: &Endpoint) -> Result<(Self, mpsc::UnboundedReceiver<NetEvent>)> {
        let (read, write): (BoxRead, BoxWrite) = match endpoint {
            Endpoint::Unix(socket) => {
                let stream = UnixStream::connect(socket)
                    .await
                    .with_context(|| format!("cannot connect to {}", socket.display()))?;
                let (read, write) = tokio::io::split(stream);
                (Box::new(read), Box::new(write))
            }
            Endpoint::Tcp { addr, .. } => {
                let stream = TcpStream::connect(addr)
                    .await
                    .with_context(|| format!("cannot connect to tcp {addr}"))?;
                let (read, write) = tokio::io::split(stream);
                (Box::new(read), Box::new(write))
            }
        };

        let (out_tx, out_rx) = mpsc::unbounded_channel();
        tokio::spawn(writer_loop(write, out_rx));

        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Response>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        tokio::spawn(reader_loop(read, Arc::clone(&pending), event_tx));

        let requester = Self {
            out: out_tx,
            pending,
            next_id: Arc::new(AtomicU64::new(1)),
        };
        if let Some(token) = endpoint.token() {
            let value = requester.request("auth", json!({ "token": token })).await?;
            if value["authenticated"] != Value::Bool(true) {
                bail!("daemon rejected the remote token");
            }
        }
        Ok((requester, event_rx))
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .expect("pending mutex poisoned")
            .insert(id, tx);

        let mut line = serde_json::to_vec(&Request::new(id, method, params))?;
        line.push(b'\n');
        if self.out.send(line).is_err() {
            self.pending
                .lock()
                .expect("pending mutex poisoned")
                .remove(&id);
            bail!("daemon connection closed");
        }

        let response = match tokio::time::timeout(Duration::from_secs(60), rx).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => bail!("daemon connection closed while waiting for {method}"),
            Err(_) => bail!("daemon did not answer {method} within 60s"),
        };
        if let Some(error) = response.error {
            bail!("{}: {}", error.code, error.message);
        }
        Ok(response.result.unwrap_or(Value::Null))
    }
}

async fn writer_loop(mut write: BoxWrite, mut rx: mpsc::UnboundedReceiver<Vec<u8>>) {
    while let Some(bytes) = rx.recv().await {
        if write.write_all(&bytes).await.is_err() {
            break;
        }
        if write.flush().await.is_err() {
            break;
        }
    }
}

async fn reader_loop(
    read: BoxRead,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Response>>>>,
    events: mpsc::UnboundedSender<NetEvent>,
) {
    let mut lines = BufReader::new(read).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => match serde_json::from_str::<ServerMessage>(line.trim_end()) {
                Ok(ServerMessage::Response(response)) => {
                    if let Some(tx) = pending
                        .lock()
                        .expect("pending mutex poisoned")
                        .remove(&response.id)
                    {
                        let _ = tx.send(response);
                    }
                }
                Ok(ServerMessage::Notification(notification)) => {
                    if events.send(NetEvent::Notification(notification)).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = events.send(NetEvent::Closed(format!(
                        "invalid message from daemon: {err}"
                    )));
                    break;
                }
            },
            Ok(None) => {
                let _ = events.send(NetEvent::Closed("daemon closed the connection".into()));
                break;
            }
            Err(err) => {
                let _ = events.send(NetEvent::Closed(format!("read error: {err}")));
                break;
            }
        }
    }
    // Wake every pending request so none hangs forever.
    pending.lock().expect("pending mutex poisoned").clear();
}

/// Connect to the daemon, starting `eixd` if the Unix socket is not up yet.
pub async fn ensure_endpoint(
    endpoint: &Endpoint,
    data_dir: &Path,
    config: Option<&Path>,
) -> Result<()> {
    let Endpoint::Unix(socket) = endpoint else {
        return Ok(());
    };

    if UnixStream::connect(socket).await.is_ok() {
        return Ok(());
    }
    spawn_daemon(socket, data_dir, config)?;

    let mut last_error = None;
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        match UnixStream::connect(socket).await {
            Ok(_) => return Ok(()),
            Err(err) => last_error = Some(err),
        }
    }
    let log = data_dir.join("eixd.log");
    match last_error {
        Some(err) => bail!(
            "daemon did not start at {}: {err}\ncheck {}",
            socket.display(),
            log.display()
        ),
        None => bail!(
            "daemon did not start at {}; check {}",
            socket.display(),
            log.display()
        ),
    }
}

fn spawn_daemon(socket: &Path, data_dir: &Path, config: Option<&Path>) -> Result<()> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("cannot create data dir {}", data_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700)).ok();
    }

    let log_path = data_dir.join("eixd.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("cannot open {}", log_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&log_path, std::fs::Permissions::from_mode(0o600)).ok();
    }
    let stderr = log.try_clone()?;

    let exe = std::env::current_exe().context("cannot locate the eix-desktop executable")?;
    let sibling = exe.with_file_name("eixd");
    let program = if sibling.exists() {
        sibling
    } else {
        PathBuf::from("eixd")
    };

    let mut command = Command::new(&program);
    command
        .arg("--socket")
        .arg(socket)
        .arg("--data-dir")
        .arg(data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr));

    if let Some(config) = config {
        command.arg("--config").arg(config);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Keep the daemon alive when the desktop window receives SIGINT.
        command.process_group(0);
    }

    command.spawn().with_context(|| {
        format!(
            "cannot start {} (build the workspace with `cargo build` first)",
            program.display()
        )
    })?;
    Ok(())
}
