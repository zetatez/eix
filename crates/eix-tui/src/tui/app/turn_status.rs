//! Turn status for the statusline.
//!
//! The daemon sends tool calls and the model's own `update_plan` list, never a
//! turn phase. Tasks differ too much for a fixed pipeline (`plan → patch →
//! test → ready`): a docs edit, an investigation, and a refactor share none of
//! those steps. So the segment follows what the model actually declared: the
//! newest `update_plan` in the current turn supplies the steps, and a turn
//! without a plan (single-step work is meant to skip planning) names the tool
//! call that is running instead.
//!
//! Replaying the event log instead of tracking calls live keeps the statusline
//! right after attach/detach, history paging, and pane switches.

use super::*;

/// How one of the model's own plan steps is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StepStatus {
    Pending,
    Active,
    Completed,
}

impl StepStatus {
    pub(super) fn glyph(self) -> &'static str {
        match self {
            Self::Pending => "○",
            Self::Active => "▶",
            Self::Completed => "✓",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Step {
    pub content: String,
    pub status: StepStatus,
}

/// What the current turn is doing, in the model's own terms.
#[derive(Debug, Clone)]
pub(super) enum TurnStatus {
    /// The model's plan, in the order it declared it.
    Plan(Vec<Step>),
    /// No plan: the tool call still running, as `tool_call_summary` spells it.
    Activity(String),
}

/// Derive the statusline segment from the newest turn. Returns `None` when the
/// turn has no plan and nothing is running, which keeps plain conversation and
/// finished turns from growing a segment.
pub(super) fn status(events: &[SessionEvent]) -> Option<TurnStatus> {
    // Only the newest turn matters; finding its start keeps the per-draw cost
    // proportional to that turn rather than to the whole session.
    let start = events
        .iter()
        .rposition(|event| event.kind == EventKind::UserMessage)?;
    let turn = &events[start..];

    // The model resends the complete list on every `update_plan`, so only the
    // newest call counts: an empty list clears the plan, and older lists are
    // history rather than a fallback.
    let latest_plan = turn
        .iter()
        .rev()
        .find(|event| is_plan_call(event))
        .and_then(plan_from_call);
    if let Some(steps) = latest_plan {
        return Some(TurnStatus::Plan(steps));
    }

    // No plan: name the call that is still running, in issue order so a
    // sub-agent call does not hide the main one.
    let mut pending: Vec<(String, String)> = Vec::new();
    for event in turn {
        match event.kind {
            EventKind::ToolCall => {
                // Read in place: an `apply_patch` argument or a command
                // output can be megabytes, and this runs every frame.
                let Some(tool) = event.payload.get("tool").and_then(Value::as_str) else {
                    continue;
                };
                // A plan update is the segment itself, not work it can name.
                if tool == "update_plan" {
                    continue;
                }
                let arguments = event.payload.get("arguments").unwrap_or(&Value::Null);
                let call_id = event
                    .payload
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                pending.push((call_id, tool_call_summary(tool, arguments)));
            }
            EventKind::ToolResult => {
                if let Some(call_id) = event.payload.get("call_id").and_then(Value::as_str) {
                    pending.retain(|(pending, _)| pending != call_id);
                }
            }
            _ => {}
        }
    }
    pending.pop().map(|(_, label)| TurnStatus::Activity(label))
}

/// Read the steps of one `update_plan` call. Anything malformed is ignored
/// rather than half-rendered: the daemon validates the payload for the model.
fn plan_from_call(event: &SessionEvent) -> Option<Vec<Step>> {
    let items = event.payload.get("arguments")?.get("plan")?.as_array()?;
    let steps: Vec<Step> = items
        .iter()
        .filter_map(|item| {
            let content = item
                .get("step")
                .or_else(|| item.get("content"))
                .and_then(Value::as_str)?
                .trim();
            if content.is_empty() {
                return None;
            }
            let status = match item.get("status").and_then(Value::as_str) {
                Some("in_progress") => StepStatus::Active,
                Some("completed") => StepStatus::Completed,
                _ => StepStatus::Pending,
            };
            Some(Step {
                content: content.to_string(),
                status,
            })
        })
        .collect();
    // An empty array is how a finished plan is cleared; fall through to the
    // live activity instead of drawing an empty trail.
    (!steps.is_empty()).then_some(steps)
}

fn is_plan_call(event: &SessionEvent) -> bool {
    event.kind == EventKind::ToolCall
        && event.payload.get("tool").and_then(Value::as_str) == Some("update_plan")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(seq: u64, call_id: &str, tool: &str, arguments: Value) -> SessionEvent {
        SessionEvent::new(
            "s1",
            seq,
            EventKind::ToolCall,
            serde_json::json!({"call_id": call_id, "tool": tool, "arguments": arguments}),
        )
    }

    fn result(seq: u64, call_id: &str) -> SessionEvent {
        SessionEvent::new(
            "s1",
            seq,
            EventKind::ToolResult,
            serde_json::json!({"call_id": call_id, "tool": "x", "ok": true, "output": ""}),
        )
    }

    fn prompt(seq: u64, text: &str) -> SessionEvent {
        SessionEvent::new(
            "s1",
            seq,
            EventKind::UserMessage,
            serde_json::json!({"text": text}),
        )
    }

    fn plan(seq: u64, id: &str, steps: Value) -> SessionEvent {
        call(seq, id, "update_plan", serde_json::json!({"plan": steps}))
    }

    #[test]
    fn the_plan_is_whatever_the_model_declared() {
        // Three steps that share nothing with the old fixed pipeline.
        let events = vec![
            prompt(1, "read the parser"),
            plan(
                2,
                "c1",
                serde_json::json!([
                    {"step": "read grammar.rs", "status": "completed"},
                    {"step": "explain the precedence bug", "status": "in_progress"},
                    {"step": "answer in chat", "status": "pending"},
                ]),
            ),
        ];
        let TurnStatus::Plan(steps) = status(&events).expect("plan") else {
            panic!("expected the model's plan");
        };
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].status, StepStatus::Completed);
        assert_eq!(steps[1].content, "explain the precedence bug");
        assert_eq!(steps[1].status, StepStatus::Active);
        assert_eq!(steps[2].status, StepStatus::Pending);
    }

    #[test]
    fn the_newest_plan_wins_and_empty_clears_it() {
        let mut events = vec![
            prompt(1, "go"),
            plan(
                2,
                "c1",
                serde_json::json!([{"step": "one", "status": "in_progress"}]),
            ),
            plan(
                3,
                "c2",
                serde_json::json!([
                    {"step": "one", "status": "completed"},
                    {"step": "two", "status": "in_progress"},
                ]),
            ),
        ];
        let TurnStatus::Plan(steps) = status(&events).expect("plan") else {
            panic!("expected the model's plan");
        };
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[1].status, StepStatus::Active);

        // A cleared plan with nothing running leaves the statusline quiet.
        events.push(plan(4, "c3", serde_json::json!([])));
        assert!(status(&events).is_none());
    }

    #[test]
    fn without_a_plan_the_running_call_is_named() {
        let mut events = vec![
            prompt(1, "run the tests"),
            call(
                2,
                "c1",
                "exec_command",
                serde_json::json!({"cmd": "cargo test -p eix-tui"}),
            ),
        ];
        let Some(TurnStatus::Activity(label)) = status(&events) else {
            panic!("expected live activity");
        };
        assert!(label.contains("cargo test -p eix-tui"), "{label}");

        // The result ends the activity, and an answered turn stays quiet.
        events.push(result(3, "c1"));
        assert!(status(&events).is_none());
    }

    #[test]
    fn a_plan_beats_the_running_call() {
        let events = vec![
            prompt(1, "go"),
            plan(
                2,
                "c1",
                serde_json::json!([{"step": "only step", "status": "in_progress"}]),
            ),
            call(
                3,
                "c2",
                "exec_command",
                serde_json::json!({"cmd": "cargo test"}),
            ),
        ];
        assert!(matches!(status(&events), Some(TurnStatus::Plan(steps)) if steps.len() == 1));
    }

    #[test]
    fn only_the_newest_turn_is_considered() {
        let events = vec![
            prompt(1, "first"),
            plan(
                2,
                "c1",
                serde_json::json!([{"step": "old step", "status": "in_progress"}]),
            ),
            prompt(3, "second"),
        ];
        assert!(status(&events).is_none());
        assert!(status(&events[..2]).is_some());
    }
}
