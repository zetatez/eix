//! Minimal CLI-side client for the daemon protocol, plus lazy daemon startup.

use std::collections::VecDeque;
use std::path::Path;

use anyhow::{bail, Context, Result};
pub use eix_core::transport::frontend::{
    connect_stream, daemon_command, daemon_exe_name, daemon_program, daemon_start_error,
    endpoint_target, ensure_endpoint, ensure_endpoint_with_overrides, ensure_running,
    resolve_endpoint, resolve_endpoint_with_default, wait_ready, BoxRead, BoxWrite,
    CONNECT_ATTEMPTS, CONNECT_BACKOFF, WINDOWS_DAEMON_FLAGS,
};
use eix_core::{Endpoint, Notification, Request, ServerMessage};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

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
