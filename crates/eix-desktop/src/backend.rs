//! Background command/event pump for the desktop frontend.
//!
//! The UI thread stays synchronous; one Tokio runtime owns the socket and
//! turns high-level commands into JSON-RPC calls. Results and daemon
//! notifications flow back through a std channel that egui polls each frame.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;

use anyhow::Result;
use eix_core::{
    ApprovalDecision, ApprovalInfo, ApprovalListResult, ApprovalScope, AttachResult,
    ContextLedgerResult, Endpoint, HelloResult, ModelListResult, Notification, Project, Session,
    SessionList, SessionMode, SessionResult, TodoItem, UndoResult, WorkspaceDiffResult,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::client::{ensure_endpoint, NetEvent, Requester};

/// Event channel plus the wakeup that makes the egui thread look at it.
///
/// The window is idle between frames (`eframe` sleeps until input or a repaint
/// request), so a background event alone would sit in the channel until the
/// user moved the mouse. Every send therefore requests a repaint.
#[derive(Clone)]
struct EventSink {
    tx: std_mpsc::Sender<Event>,
    ctx: egui::Context,
}

impl EventSink {
    fn send(&self, event: Event) -> Result<(), Event> {
        let sent = self.tx.send(event);
        self.ctx.request_repaint();
        sent.map_err(|err| err.0)
    }
}

#[derive(Debug)]
pub enum Command {
    RefreshSessions,
    Attach(String),
    Create {
        name: Option<String>,
        cwd: PathBuf,
        model: Option<String>,
        worktree: bool,
        mode: Option<SessionMode>,
    },
    Submit {
        session_id: String,
        text: String,
        images: Vec<String>,
    },
    Cancel(String),
    Approval {
        session_id: String,
        approval_id: String,
        decision: ApprovalDecision,
        reason: Option<String>,
        hunks: Option<Vec<usize>>,
        scope: ApprovalScope,
    },
    Answer {
        session_id: String,
        input_id: String,
        answers: BTreeMap<String, Vec<String>>,
        option_index: Option<usize>,
    },
    SetMode {
        session_id: String,
        mode: SessionMode,
    },
    SetModel {
        session_id: String,
        model: Option<String>,
    },
    SetInterrupt {
        session_id: String,
        policy: eix_core::InterruptPolicy,
    },
    ListModels {
        refresh: bool,
    },
    ClearContext(String),
    CompactContext(String),
    ContextInfo(String),
    LoadHistory {
        session_id: String,
        before_seq: u64,
    },
    /// Pull every stored event after `after_seq` after the live stream dropped
    /// notifications, so the transcript catches up without a full re-attach.
    Resync {
        session_id: String,
        after_seq: u64,
    },
    Rename {
        session_id: String,
        name: String,
    },
    SetCwd {
        session_id: String,
        path: String,
    },
    Archive {
        session_id: String,
        archived: bool,
    },
    Delete(String),
    DeleteProject(String),
    Approvals(Option<String>),
    Todos(String),
    Undo(String),
    Redo(String),
    Fork {
        session_id: String,
        at_seq: Option<u64>,
        name: Option<String>,
        worktree: bool,
    },
    Export(String),
    Diff {
        session_id: String,
        staged: bool,
    },
    DraftGet(String),
    DraftSet {
        session_id: String,
        text: String,
    },
    WorktreeCreate {
        session_id: String,
        name: Option<String>,
    },
    WorktreeRemove {
        session_id: String,
        force: bool,
    },
}

#[derive(Debug)]
pub enum Event {
    Hello(HelloResult),
    Sessions {
        sessions: Vec<Session>,
        projects: Vec<Project>,
    },
    ProjectDeleted(String),
    Attached(Box<AttachResult>),
    Session(Session),
    Models(ModelListResult),
    Context {
        session_id: String,
        ledger: Box<ContextLedgerResult>,
    },
    Approvals {
        session_id: Option<String>,
        approvals: Vec<ApprovalInfo>,
    },
    History {
        session_id: String,
        events: Vec<eix_core::Event>,
        has_more: bool,
    },
    Todos {
        session_id: String,
        items: Vec<TodoItem>,
    },
    Undone {
        session_id: String,
        redo: bool,
        result: UndoResult,
    },
    Forked(Session),
    Diff {
        session_id: String,
        staged: bool,
        result: WorkspaceDiffResult,
    },
    Exported {
        session_id: String,
        json: String,
    },
    Draft {
        session_id: String,
        text: String,
    },
    WorktreeCreated(Session),
    WorktreeRemoved {
        session_id: String,
        removed: bool,
        message: String,
    },
    Resynced {
        session_id: String,
        events: Vec<eix_core::Event>,
    },
    ApprovalResult {
        session_id: String,
        accepted: bool,
    },
    InputResult {
        session_id: String,
        accepted: bool,
    },
    Notification(Notification),
    Error {
        context: String,
        message: String,
    },
    Closed(String),
}

pub struct Backend {
    commands: mpsc::UnboundedSender<Command>,
    events: std_mpsc::Receiver<Event>,
}

impl Backend {
    pub fn spawn(
        endpoint: Endpoint,
        data_dir: PathBuf,
        config: Option<PathBuf>,
        ctx: egui::Context,
    ) -> Self {
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = std_mpsc::channel();
        let events = EventSink { tx: event_tx, ctx };

        std::thread::Builder::new()
            .name("eix-desktop-backend".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(err) => {
                        let _ = events.send(Event::Error {
                            context: "runtime".into(),
                            message: format!("cannot start async runtime: {err}"),
                        });
                        return;
                    }
                };
                runtime.block_on(run(endpoint, data_dir, config, command_rx, events));
            })
            .expect("cannot spawn backend thread");

        Self {
            commands: command_tx,
            events: event_rx,
        }
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    pub fn try_recv(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }
}

async fn run(
    endpoint: Endpoint,
    data_dir: PathBuf,
    config: Option<PathBuf>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: EventSink,
) {
    if let Err(err) = ensure_endpoint(&endpoint, &data_dir, config.as_deref()).await {
        let _ = events.send(Event::Error {
            context: "connect".into(),
            message: format!("{err:#}"),
        });
        return;
    }

    let (requester, mut net) = match Requester::connect(&endpoint).await {
        Ok(pair) => pair,
        Err(err) => {
            let _ = events.send(Event::Error {
                context: "connect".into(),
                message: format!("{err:#}"),
            });
            return;
        }
    };

    match requester.request("hello", Value::Null).await {
        Ok(value) => match serde_json::from_value::<HelloResult>(value) {
            Ok(hello) => {
                let _ = events.send(Event::Hello(hello));
            }
            Err(err) => {
                let _ = events.send(Event::Error {
                    context: "hello".into(),
                    message: format!("invalid hello response: {err}"),
                });
            }
        },
        Err(err) => {
            let _ = events.send(Event::Error {
                context: "hello".into(),
                message: format!("{err:#}"),
            });
        }
    }

    // Run commands on their own task. Awaiting a request in this loop used to
    // stall notification delivery, so a slow `session.attach` or model refresh
    // froze live output for as long as the daemon took to answer.
    let command_requester = requester.clone();
    let command_events = events.clone();
    let worker = tokio::spawn(async move {
        while let Some(command) = commands.recv().await {
            if let Err(err) = dispatch(command, &command_requester, &command_events).await {
                let _ = command_events.send(Event::Error {
                    context: "request".into(),
                    message: format!("{err:#}"),
                });
            }
        }
    });

    while let Some(event) = net.recv().await {
        match event {
            NetEvent::Notification(notification) => {
                if events.send(Event::Notification(notification)).is_err() {
                    report_terminal(&events, "the window stopped listening");
                    break;
                }
            }
            NetEvent::Closed(reason) => {
                // The reason must survive even if the UI is already gone: that
                // is exactly when someone needs it in the log.
                if events.send(Event::Closed(reason.clone())).is_err() {
                    eprintln!("eix-desktop: connection closed: {reason}");
                }
                break;
            }
        }
    }
    worker.abort();
}

/// Publish a terminal error, falling back to the log when nobody listens.
fn report_terminal(events: &EventSink, reason: &str) {
    if events.send(Event::Closed(reason.to_string())).is_err() {
        eprintln!("eix-desktop: connection closed: {reason}");
    }
}

async fn dispatch(command: Command, requester: &Requester, events: &EventSink) -> Result<()> {
    match command {
        Command::RefreshSessions => {
            // Ask for archived threads too; the rail hides them unless the
            // user opts in, but otherwise the setting would have nothing to
            // reveal.
            let value = requester
                .request("session.list", json!({ "include_archived": true }))
                .await?;
            let list: SessionList = serde_json::from_value(value)?;
            let _ = events.send(Event::Sessions {
                sessions: list.sessions,
                projects: list.projects,
            });
        }
        Command::Attach(session_id) => {
            let value = requester
                .request(
                    "session.attach",
                    json!({ "session_id": session_id, "tail": 1000 }),
                )
                .await?;
            let attached: AttachResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Attached(Box::new(attached)));
        }
        Command::Create {
            name,
            cwd,
            model,
            worktree,
            mode,
        } => {
            let value = requester
                .request(
                    "session.create",
                    json!({
                        "cwd": cwd,
                        "name": name,
                        "model": model,
                        "worktree": worktree,
                        "mode": mode,
                    }),
                )
                .await?;
            let result: SessionResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Session(result.session));
        }
        Command::Submit {
            session_id,
            text,
            images,
        } => {
            let value = requester
                .request(
                    "prompt.submit",
                    json!({
                        "session_id": session_id,
                        "text": text,
                        "images": images,
                    }),
                )
                .await?;
            let result: eix_core::SubmitResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Session(result.session));
        }
        Command::Cancel(session_id) => {
            let value = requester
                .request("prompt.cancel", json!({ "session_id": session_id }))
                .await?;
            let _: eix_core::CancelResult = serde_json::from_value(value)?;
        }
        Command::Approval {
            session_id,
            approval_id,
            decision,
            reason,
            hunks,
            scope,
        } => {
            let value = requester
                .request(
                    "approval.respond",
                    json!({
                        "session_id": session_id,
                        "approval_id": approval_id,
                        "decision": decision,
                        "reason": reason,
                        "hunks": hunks,
                        "scope": scope,
                    }),
                )
                .await?;
            let result: eix_core::ApprovalResult = serde_json::from_value(value)?;
            let _ = events.send(Event::ApprovalResult {
                session_id,
                accepted: result.accepted,
            });
        }
        Command::Answer {
            session_id,
            input_id,
            answers,
            option_index,
        } => {
            let value = requester
                .request(
                    "input.respond",
                    json!({
                        "session_id": session_id,
                        "input_id": input_id,
                        "answers": answers,
                        "option_index": option_index,
                    }),
                )
                .await?;
            let result: eix_core::InputResult = serde_json::from_value(value)?;
            let _ = events.send(Event::InputResult {
                session_id,
                accepted: result.accepted,
            });
        }
        Command::SetMode { session_id, mode } => {
            let value = requester
                .request(
                    "session.mode",
                    json!({ "session_id": session_id, "mode": mode, "temporary": false }),
                )
                .await?;
            let result: SessionResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Session(result.session));
        }
        Command::SetModel { session_id, model } => {
            let value = requester
                .request(
                    "session.model",
                    json!({ "session_id": session_id, "model": model }),
                )
                .await?;
            let result: SessionResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Session(result.session));
        }
        Command::SetInterrupt { session_id, policy } => {
            let value = requester
                .request(
                    "session.interrupt",
                    json!({ "session_id": session_id, "policy": policy }),
                )
                .await?;
            let result: SessionResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Session(result.session));
        }
        Command::ListModels { refresh } => {
            let value = requester
                .request("model.list", json!({ "refresh": refresh }))
                .await?;
            let result: ModelListResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Models(result));
        }
        Command::ClearContext(session_id) => {
            let value = requester
                .request("context.clear", json!({ "session_id": session_id }))
                .await?;
            let result: ContextLedgerResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Context {
                session_id,
                ledger: Box::new(result),
            });
        }
        Command::CompactContext(session_id) => {
            let value = requester
                .request(
                    "context.compact",
                    json!({ "session_id": session_id, "generate": true }),
                )
                .await?;
            let _: eix_core::ContextCompactResult = serde_json::from_value(value)?;
        }
        Command::ContextInfo(session_id) => {
            let value = requester
                .request("context.info", json!({ "session_id": session_id }))
                .await?;
            let result: ContextLedgerResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Context {
                session_id,
                ledger: Box::new(result),
            });
        }
        Command::LoadHistory {
            session_id,
            before_seq,
        } => {
            let value = requester
                .request(
                    "session.events",
                    json!({
                        "session_id": session_id,
                        "before_seq": before_seq,
                        "limit": 500,
                    }),
                )
                .await?;
            let result: eix_core::EventsResult = serde_json::from_value(value)?;
            let _ = events.send(Event::History {
                session_id,
                events: result.events,
                has_more: result.has_more,
            });
        }
        Command::Resync {
            session_id,
            after_seq,
        } => {
            let mut cursor = after_seq;
            let mut missed = Vec::new();
            loop {
                let value = requester
                    .request(
                        "session.events",
                        json!({
                            "session_id": session_id,
                            "after_seq": cursor,
                            "limit": 500,
                        }),
                    )
                    .await?;
                let result: eix_core::EventsResult = serde_json::from_value(value)?;
                let next = result.events.last().map(|event| event.seq);
                missed.extend(result.events);
                match next {
                    Some(seq) if seq > cursor => cursor = seq,
                    // No forward progress with more pages pending would spin.
                    _ => break,
                }
                if !result.has_more {
                    break;
                }
            }
            let _ = events.send(Event::Resynced {
                session_id,
                events: missed,
            });
        }
        Command::Rename { session_id, name } => {
            let value = requester
                .request(
                    "session.rename",
                    json!({ "session_id": session_id, "name": name }),
                )
                .await?;
            let result: SessionResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Session(result.session));
        }
        Command::SetCwd { session_id, path } => {
            let value = requester
                .request(
                    "session.cd",
                    json!({ "session_id": session_id, "path": path }),
                )
                .await?;
            let result: SessionResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Session(result.session));
        }
        Command::Archive {
            session_id,
            archived,
        } => {
            let value = requester
                .request(
                    "session.archive",
                    json!({ "session_id": session_id, "archived": archived }),
                )
                .await?;
            let result: SessionResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Session(result.session));
        }
        Command::Delete(session_id) => {
            requester
                .request("session.delete", json!({ "session_id": session_id }))
                .await?;
            // Refresh so the window can open the next thread instead of
            // sitting on an empty pane.
            let value = requester
                .request("session.list", json!({ "include_archived": true }))
                .await?;
            let list: SessionList = serde_json::from_value(value)?;
            let _ = events.send(Event::Sessions {
                sessions: list.sessions,
                projects: list.projects,
            });
        }
        Command::DeleteProject(project_id) => {
            requester
                .request("project.delete", json!({ "project_id": project_id }))
                .await?;
            let _ = events.send(Event::ProjectDeleted(project_id));
            let value = requester
                .request("session.list", json!({ "include_archived": true }))
                .await?;
            let list: SessionList = serde_json::from_value(value)?;
            let _ = events.send(Event::Sessions {
                sessions: list.sessions,
                projects: list.projects,
            });
        }
        Command::Approvals(session_id) => {
            let value = requester
                .request("approval.list", json!({ "session_id": session_id }))
                .await?;
            let result: ApprovalListResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Approvals {
                session_id,
                approvals: result.approvals,
            });
        }
        Command::Todos(session_id) => {
            let value = requester
                .request("session.todos", json!({ "session_id": session_id }))
                .await?;
            let result: eix_core::TodoList = serde_json::from_value(value)?;
            let _ = events.send(Event::Todos {
                session_id,
                items: result.items,
            });
        }
        Command::Undo(session_id) => {
            let value = requester
                .request("session.undo", json!({ "session_id": session_id }))
                .await?;
            let result: UndoResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Undone {
                session_id,
                redo: false,
                result,
            });
        }
        Command::Redo(session_id) => {
            let value = requester
                .request("session.redo", json!({ "session_id": session_id }))
                .await?;
            let result: UndoResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Undone {
                session_id,
                redo: true,
                result,
            });
        }
        Command::Fork {
            session_id,
            at_seq,
            name,
            worktree,
        } => {
            let value = requester
                .request(
                    "session.fork",
                    json!({
                        "session_id": session_id,
                        "at_seq": at_seq,
                        "name": name,
                        "worktree": worktree,
                    }),
                )
                .await?;
            let result: SessionResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Forked(result.session));
        }
        Command::Export(session_id) => {
            let value = requester
                .request("session.export", json!({ "session_id": session_id }))
                .await?;
            let result: eix_core::SessionExportResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Exported {
                session_id,
                json: result.json,
            });
        }
        Command::Diff { session_id, staged } => {
            let value = requester
                .request(
                    "session.diff",
                    json!({ "session_id": session_id, "staged": staged }),
                )
                .await?;
            let result: WorkspaceDiffResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Diff {
                session_id,
                staged,
                result,
            });
        }
        Command::DraftGet(session_id) => {
            let value = requester
                .request("draft.get", json!({ "session_id": session_id }))
                .await?;
            let result: eix_core::DraftResult = serde_json::from_value(value)?;
            let _ = events.send(Event::Draft {
                session_id,
                text: result.text,
            });
        }
        Command::DraftSet { session_id, text } => {
            requester
                .request(
                    "draft.set",
                    json!({ "session_id": session_id, "text": text }),
                )
                .await?;
        }
        Command::WorktreeCreate { session_id, name } => {
            let value = requester
                .request(
                    "session.worktree.create",
                    json!({ "session_id": session_id, "name": name }),
                )
                .await?;
            let result: SessionResult = serde_json::from_value(value)?;
            let _ = events.send(Event::WorktreeCreated(result.session));
        }
        Command::WorktreeRemove { session_id, force } => {
            let value = requester
                .request(
                    "session.worktree.remove",
                    json!({ "session_id": session_id, "force": force }),
                )
                .await?;
            let result: eix_core::WorktreeRemoveResult = serde_json::from_value(value)?;
            let _ = events.send(Event::WorktreeRemoved {
                session_id,
                removed: result.removed,
                message: result.message,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A queued event must also wake the window: eframe otherwise sleeps until
    /// the next input, freezing streaming output and live cards until the user
    /// happens to move the mouse.
    #[test]
    fn backend_events_wake_the_ui() {
        let ctx = egui::Context::default();
        let (tx, rx) = std_mpsc::channel();
        let events = EventSink {
            tx,
            ctx: ctx.clone(),
        };
        assert!(!ctx.has_requested_repaint());

        assert!(events.send(Event::Closed("done".into())).is_ok());

        match rx.try_recv().expect("event is queued") {
            Event::Closed(reason) => assert_eq!(reason, "done"),
            other => panic!("expected Closed, got {other:?}"),
        }
        assert!(ctx.has_requested_repaint(), "the UI was not woken");
    }
}
