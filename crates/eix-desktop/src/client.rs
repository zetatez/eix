//! Socket client for `eixd`.
//!
//! The desktop window must keep reading notifications while it sends requests,
//! so the connection is split into a writer task and a reader task. Responses
//! are routed back to the caller by request id; notifications are forwarded to
//! the UI loop. This mirrors the TUI's transport, but lives in its own crate so
//! the desktop frontend never depends on TUI internals.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use std::time::Duration;

use anyhow::{bail, Result};
use eix_core::{Endpoint, Notification, Request, Response, ServerMessage};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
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
    /// How long one request waits for its response. Injectable so a test can
    /// observe the timeout path without waiting a minute.
    timeout: Duration,
}

/// Wall-clock budget for one request, matching the TUI's behaviour.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

impl Requester {
    /// The pending map, usable even after a panic poisoned the mutex.
    ///
    /// A poisoned map is only a signalling detail: the sender entries inside
    /// it are still valid `oneshot` senders, so recovering the guard keeps the
    /// window answering instead of panicking on every later request.
    fn pending_lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<Response>>> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub async fn connect(endpoint: &Endpoint) -> Result<(Self, mpsc::UnboundedReceiver<NetEvent>)> {
        // One connect path for every frontend: Unix socket, Windows named pipe
        // and TCP all resolve through `eix-core`.
        let (read, write) = eix_core::transport::frontend::connect_stream(endpoint).await?;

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
            timeout: REQUEST_TIMEOUT,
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
        self.pending_lock().insert(id, tx);

        let mut line = serde_json::to_vec(&Request::new(id, method, params))?;
        line.push(b'\n');
        if self.out.send(line).is_err() {
            self.pending_lock().remove(&id);
            bail!("daemon connection closed");
        }

        let response = match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => bail!("daemon connection closed while waiting for {method}"),
            Err(_) => {
                // A timed-out request must not stay registered: nobody will
                // receive the answer, and a silent daemon would grow the map
                // without bound.
                self.pending_lock().remove(&id);
                bail!("daemon did not answer {method} within {:?}", self.timeout)
            }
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
                    let tx = pending
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&response.id);
                    if let Some(tx) = tx {
                        let _ = tx.send(response);
                    }
                }
                Ok(ServerMessage::Notification(notification)) => {
                    if events.send(NetEvent::Notification(notification)).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    send_closed(&events, format!("invalid message from daemon: {err}"));
                    break;
                }
            },
            Ok(None) => {
                send_closed(&events, "daemon closed the connection".into());
                break;
            }
            Err(err) => {
                send_closed(&events, format!("read error: {err}"));
                break;
            }
        }
    }
    // Wake every pending request so none hangs forever.
    pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}

/// Publish a terminal event, keeping the reason even when nobody listens.
///
/// If the UI receiver was dropped, `send` fails and the reason would vanish
/// with it. Print it instead: the window may be gone, but the reason a
/// connection ended must stay discoverable in the log.
fn send_closed(events: &mpsc::UnboundedSender<NetEvent>, reason: String) {
    if events.send(NetEvent::Closed(reason.clone())).is_err() {
        eprintln!("eix-desktop: connection closed: {reason}");
    }
}

/// Connect to the daemon, starting `eixd` if the Unix socket is not up yet.
pub async fn ensure_endpoint(
    endpoint: &Endpoint,
    data_dir: &Path,
    config: Option<&Path>,
) -> Result<()> {
    // One implementation, shared with the TUI: endpoint resolution, the
    // platform transport, the daemon launch and the retry loop all live in
    // `eix-core`, so this crate does not depend on the TUI.
    eix_core::transport::frontend::ensure_endpoint(endpoint, data_dir, config).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requester(out: mpsc::UnboundedSender<Vec<u8>>) -> Requester {
        Requester {
            out,
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: Arc::new(AtomicU64::new(1)),
            timeout: REQUEST_TIMEOUT,
        }
    }

    /// A panic while the pending map was locked must not poison every later
    /// request: the window reports the failure instead of panicking itself.
    #[tokio::test]
    async fn a_poisoned_pending_map_still_returns_an_error() {
        let (tx, rx) = mpsc::unbounded_channel();
        // No writer: the send fails at once, so the test never waits 60s.
        drop(rx);
        let client = requester(tx);
        let pending = Arc::clone(&client.pending);
        let poisoned = std::panic::catch_unwind(move || {
            let _guard = pending.lock().expect("first lock");
            panic!("poison the pending map");
        });
        assert!(poisoned.is_err(), "the helper panic must propagate");
        assert!(client.pending.is_poisoned(), "the map is now poisoned");

        let error = client
            .request("ping", json!({}))
            .await
            .expect_err("a dead writer is an error, not a panic");
        assert!(
            format!("{error:#}").contains("daemon connection closed"),
            "{error:#}"
        );
        // The poison flag itself is permanent; what matters is that it never
        // turns into a panic again.
        let second = client
            .request("ping", json!({}))
            .await
            .expect_err("a second request recovers the guard the same way");
        assert!(
            format!("{second:#}").contains("daemon connection closed"),
            "{second:#}"
        );
    }

    /// A socket that is not there is a readable error naming the path, not a
    /// panic and not a hang.
    #[tokio::test]
    async fn a_missing_socket_is_reported_with_its_path() {
        let path = std::env::temp_dir().join(format!(
            "eix-no-such-socket-{}-{}.sock",
            std::process::id(),
            line!()
        ));
        assert!(!path.exists(), "the fixture path must not exist");

        // `connect_stream` returns boxed trait objects, which are not `Debug`,
        // so the failure is matched rather than unwrapped.
        match eix_core::transport::frontend::connect_stream(&Endpoint::Unix(path.clone())).await {
            Ok(_) => panic!("a missing socket must not connect"),
            Err(error) => {
                let text = format!("{error:#}");
                assert!(text.contains(&path.display().to_string()), "{text}");
            }
        }
    }

    /// A daemon that never answers must surface the timeout instead of hanging
    /// the window forever; the budget is injectable so the test is fast.
    #[tokio::test]
    async fn a_silent_daemon_times_out_instead_of_hanging() {
        let (tx, _rx) = mpsc::unbounded_channel();
        // The receiver stays alive, so the write succeeds and the request waits.
        let mut client = requester(tx);
        client.timeout = Duration::from_millis(40);

        let started = std::time::Instant::now();
        let error = client
            .request("session.list", json!({}))
            .await
            .expect_err("no response is a timeout");
        let elapsed = started.elapsed();
        let text = format!("{error:#}");
        assert!(text.contains("did not answer session.list"), "{text}");
        assert!(text.contains("40ms"), "names the real budget: {text}");
        assert!(elapsed < Duration::from_secs(2), "bounded: {elapsed:?}");
        // The timed-out request must not stay registered.
        assert!(client.pending.lock().unwrap().is_empty());
    }

    /// When the reader sees the peer close, every pending request is woken and
    /// the map is empty: nothing can hang forever after a disconnect.
    #[tokio::test]
    async fn a_disconnect_clears_the_pending_map() {
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Response>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (tx, _rx) = oneshot::channel();
        pending.lock().unwrap().insert(7, tx);
        assert_eq!(pending.lock().unwrap().len(), 1);

        // An empty reader behaves like a socket the daemon closed: EOF at once.
        let read: BoxRead = Box::new(tokio::io::empty());
        let (events, mut closed) = mpsc::unbounded_channel();
        reader_loop(read, Arc::clone(&pending), events).await;

        assert!(
            pending.lock().unwrap().is_empty(),
            "no request may outlive the connection"
        );
        match closed.try_recv().expect("a terminal event") {
            NetEvent::Closed(reason) => {
                assert_eq!(reason, "daemon closed the connection");
            }
            other => panic!("expected Closed, got {other:?}"),
        }
    }
}
