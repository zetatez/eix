//! Split socket connection: one writer task, one reader task.
//!
//! The TUI needs to read notifications continuously while it also sends
//! requests (submit, cancel, attach), so a request/response-only client cannot
//! own the socket. Responses are routed by id; notifications go to the UI.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Result};
use eix_core::{Endpoint, Notification, Request, Response, ServerMessage};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

type BoxRead = Box<dyn AsyncRead + Unpin + Send>;
type BoxWrite = Box<dyn AsyncWrite + Unpin + Send>;

/// How long one RPC waits for its response before failing with a timeout.
pub const RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// After this long without a response the request is marked slow, so the
/// status bar can show `waiting for daemon…` instead of a frozen frame.
pub const RPC_SLOW_AFTER: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum NetEvent {
    Notification(Notification),
    Closed(String),
}

#[derive(Clone)]
pub struct Requester {
    out: mpsc::Sender<Vec<u8>>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Response>>>>,
    next_id: Arc<AtomicU64>,
    /// Shared with whoever renders progress: true while some request has
    /// waited past [`RPC_SLOW_AFTER`] and is still unanswered.
    slow: Arc<AtomicBool>,
}

impl Requester {
    pub async fn connect(endpoint: &Endpoint) -> Result<(Self, mpsc::Receiver<NetEvent>)> {
        // One connect path for every frontend: the transport picks the Unix
        // socket, named pipe or TCP stream, so this file holds no per-platform
        // dialling code.
        let (read, write) = crate::client::connect_stream(endpoint).await?;

        // Bounded channels give the UI flow control: a stalled frame briefly
        // pauses the socket reader instead of letting notifications pile up in
        // memory without limit.
        let (out_tx, out_rx) = mpsc::channel(256);
        tokio::spawn(writer_loop(write, out_rx));

        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Response>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (event_tx, event_rx) = mpsc::channel(2048);
        tokio::spawn(reader_loop(read, Arc::clone(&pending), event_tx));

        let requester = Self {
            out: out_tx,
            pending,
            next_id: Arc::new(AtomicU64::new(1)),
            slow: Arc::new(AtomicBool::new(false)),
        };
        if let Some(token) = endpoint.token() {
            let value = requester.request("auth", json!({ "token": token })).await?;
            if value["authenticated"] != Value::Bool(true) {
                bail!("daemon rejected the remote token");
            }
        }
        Ok((requester, event_rx))
    }

    /// The shared slow-request flag. Readers poll it without holding the
    /// requester or blocking the event loop.
    pub fn slow_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.slow)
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
        if self.out.send(line).await.is_err() {
            self.pending
                .lock()
                .expect("pending mutex poisoned")
                .remove(&id);
            bail!("daemon connection closed");
        }

        let mut rx = rx;
        let response = match await_response(&mut rx, &self.slow, RPC_SLOW_AFTER, RPC_TIMEOUT).await
        {
            WaitOutcome::Response(response) => response,
            WaitOutcome::Closed => bail!("daemon connection closed while waiting for {method}"),
            WaitOutcome::Timeout => bail!("{}", timeout_message(method, RPC_TIMEOUT)),
        };
        if let Some(error) = response.error {
            bail!("{}: {}", error.code, error.message);
        }
        Ok(response.result.unwrap_or(Value::Null))
    }
}

/// Outcome of one response wait, shared by production and tests.
#[derive(Debug)]
enum WaitOutcome {
    Response(Response),
    Closed,
    Timeout,
}

/// Wait for a response in two phases so the shared `slow` flag turns on at
/// `slow_after` and always ends cleared on every exit path.
async fn await_response(
    rx: &mut oneshot::Receiver<Response>,
    slow: &Arc<AtomicBool>,
    slow_after: Duration,
    timeout: Duration,
) -> WaitOutcome {
    match tokio::time::timeout(slow_after, &mut *rx).await {
        Ok(Ok(response)) => {
            slow.store(false, Ordering::Relaxed);
            WaitOutcome::Response(response)
        }
        Ok(Err(_)) => {
            slow.store(false, Ordering::Relaxed);
            WaitOutcome::Closed
        }
        Err(_) => {
            slow.store(true, Ordering::Relaxed);
            let remaining = timeout.saturating_sub(slow_after);
            let outcome = match tokio::time::timeout(remaining, &mut *rx).await {
                Ok(Ok(response)) => WaitOutcome::Response(response),
                Ok(Err(_)) => WaitOutcome::Closed,
                Err(_) => WaitOutcome::Timeout,
            };
            slow.store(false, Ordering::Relaxed);
            outcome
        }
    }
}

pub(crate) fn timeout_message(method: &str, timeout: Duration) -> String {
    if timeout < Duration::from_secs(1) {
        format!(
            "daemon did not answer {method} within {}ms",
            timeout.as_millis()
        )
    } else {
        format!(
            "daemon did not answer {method} within {}s",
            timeout.as_secs()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn slow_flag_turns_on_after_the_threshold_and_clears() {
        let slow = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = oneshot::channel::<Response>();
        let flag = Arc::clone(&slow);
        let task = tokio::spawn(async move {
            let mut rx = rx;
            await_response(
                &mut rx,
                &flag,
                Duration::from_millis(20),
                Duration::from_millis(50),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert!(
            slow.load(Ordering::Relaxed),
            "slow flag on after 20ms threshold"
        );
        assert!(matches!(task.await.unwrap(), WaitOutcome::Timeout));
        assert!(
            !slow.load(Ordering::Relaxed),
            "slow flag cleared on timeout"
        );
    }

    #[tokio::test]
    async fn slow_flag_clears_when_the_response_arrives() {
        let slow = Arc::new(AtomicBool::new(false));
        let (tx, rx) = oneshot::channel::<Response>();
        let flag = Arc::clone(&slow);
        let task = tokio::spawn(async move {
            let mut rx = rx;
            await_response(
                &mut rx,
                &flag,
                Duration::from_millis(20),
                Duration::from_millis(500),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert!(
            slow.load(Ordering::Relaxed),
            "slow flag on before the reply"
        );
        tx.send(Response {
            id: 1,
            result: Some(json!({"ok": true})),
            error: None,
        })
        .unwrap();
        let outcome = task.await.unwrap();
        assert!(matches!(outcome, WaitOutcome::Response(_)));
        assert!(
            !slow.load(Ordering::Relaxed),
            "slow flag cleared on response"
        );
    }

    #[test]
    fn timeout_message_names_the_method_and_bound() {
        let text = timeout_message("session.list", RPC_TIMEOUT);
        assert_eq!(text, "daemon did not answer session.list within 10s");
        let short = timeout_message("sleep", Duration::from_millis(50));
        assert!(short.contains("within"), "{short}");
        assert!(short.contains("50ms"), "{short}");
    }
}

async fn writer_loop(mut write: BoxWrite, mut rx: mpsc::Receiver<Vec<u8>>) {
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
    events: mpsc::Sender<NetEvent>,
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
                    if events
                        .send(NetEvent::Notification(notification))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(err) => {
                    let _ = events
                        .send(NetEvent::Closed(format!(
                            "invalid message from daemon: {err}"
                        )))
                        .await;
                    break;
                }
            },
            Ok(None) => {
                let _ = events
                    .send(NetEvent::Closed("daemon closed the connection".into()))
                    .await;
                break;
            }
            Err(err) => {
                let _ = events
                    .send(NetEvent::Closed(format!("read error: {err}")))
                    .await;
                break;
            }
        }
    }
    // Wake every pending request so none hangs forever.
    pending.lock().expect("pending mutex poisoned").clear();
}
