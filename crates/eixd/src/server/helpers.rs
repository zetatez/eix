use super::*;

pub(super) async fn wait_for_cancel(cancel: &crate::cancel::Cancel) {
    cancel.cancelled().await;
}

/// Milliseconds since a tool call entered the dispatcher. Early rejections
/// record a real (short) duration instead of a constant zero, so latency
/// histograms are not polluted by a bucket of fake samples.
pub(super) fn tool_call_elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

/// Tools whose repeated invocation is safe and whose failure can be caused by
/// a transient backend rather than the request itself. `exec_command` is
/// deliberately absent: a failed or timed-out command may already have changed
/// the workspace.
pub(super) fn tool_retry_safe(tool: &str) -> bool {
    matches!(
        tool,
        "web_fetch"
            | "web_search"
            | "lsp_diagnostics"
            | "lsp_definition"
            | "lsp_references"
            | "lsp_hover"
            | "lsp_document_symbols"
            | "view_image"
            | "mcp_read_resource"
            | "mcp_list_resources"
            | "mcp_list_resource_templates"
            | "mcp_list_prompts"
            | "mcp_get_prompt"
    )
}

/// Transient tool failures worth another attempt. This is intentionally
/// narrower than the provider matcher: local tool errors are usually
/// deterministic (missing path, bad arguments), and retrying them only delays
/// the model's chance to fix the request.
pub(super) fn tool_error_is_transient(output: &str) -> bool {
    let output = output.to_ascii_lowercase();
    [
        "timed out",
        "timeout",
        "deadline exceeded",
        "connection reset",
        "connection refused",
        "connection aborted",
        "connection closed",
        "broken pipe",
        "reset by peer",
        "temporarily unavailable",
        "temporary failure",
        "resource temporarily unavailable",
        "try again",
        "network error",
        "network is unreachable",
        "socket hang up",
        "unexpected eof",
        "unexpected end",
        "stream interrupted",
        "bad gateway",
        "service unavailable",
        "server not ready",
        "not running yet",
        "still initializing",
        "econnreset",
        "econnrefused",
        "etimedout",
        "eai_again",
        "http 429",
        "http 500",
        "http 502",
        "http 503",
        "http 504",
    ]
    .iter()
    .any(|needle| output.contains(needle))
}

pub(super) fn retry_delay(
    base: Duration,
    max: Duration,
    attempt: u32,
    retry_after: Option<Duration>,
) -> Duration {
    if let Some(after) = retry_after {
        return after.clamp(Duration::from_millis(1), max);
    }
    let factor = 1u32 << attempt.saturating_sub(1).min(20);
    base.saturating_mul(factor).min(max)
}

/// Class-aware backoff. Rate limits use a one-second floor and every class
/// gets jitter so a fleet of agents does not retry in lockstep.
///
/// `Retry-After` is treated as a floor rather than a replacement: gateways that
/// always answer `Retry-After: 5` used to pin every retry to 5s, so exponential
/// backoff never grew and a long outage was hammered at a fixed rate.
pub(super) fn retry_delay_for_class(
    base: Duration,
    max: Duration,
    attempt: u32,
    retry_after: Option<Duration>,
    class: RetryClass,
) -> Duration {
    let base = base.max(class.backoff_floor());
    let exponential = retry_delay(base, max, attempt, None);
    let delay = retry_after.map_or(exponential, |after| exponential.max(after));
    jitter(delay).min(max)
}

/// Add up to 25% jitter. UUID v4 is already part of the daemon and gives us a
/// cheap source of entropy without another dependency.
pub(super) fn jitter(delay: Duration) -> Duration {
    let millis = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
    let span = (millis / 4).max(1);
    let offset = (uuid::Uuid::new_v4().as_u128() as u64) % span;
    delay.saturating_add(Duration::from_millis(offset))
}

/// Blend a new provider observation into the current estimate scale. The
/// ratio is clamped so a single anomalous usage report cannot dominate, and
/// the final scale stays within 0.5x–2x.
pub(super) fn calibrated_scale(current: f64, estimated: usize, actual: usize) -> f64 {
    if estimated == 0 || actual == 0 {
        return current;
    }
    let observed = (actual as f64 / estimated as f64).clamp(0.5, 2.0);
    (current * 0.7 + observed * 0.3).clamp(0.5, 2.0)
}

/// Sleep, but wake up promptly when the turn is cancelled.
pub(super) async fn sleep_cancellable(delay: Duration, cancel: &crate::cancel::Cancel) -> bool {
    if cancel.is_cancelled() {
        return true;
    }
    tokio::select! {
        _ = cancel.cancelled() => true,
        _ = tokio::time::sleep(delay) => false,
    }
}

/// Line ranges of files already returned in the current turn. Re-reading a
/// range that an earlier read fully covered cannot reveal new bytes until a
/// write, and long inspection loops use repeated reads as a substitute for
/// acting. Only commands the permission layer proved read-only are tracked, so
/// a parse mistake can never hide a write. Partial overlaps are allowed: the
/// model may widen a view it already has.
#[derive(Default)]
pub(super) struct ReadLedger {
    pub(super) enabled: bool,
    /// `(start, end, truncated)`. A truncated read never blocks a retry: the
    /// model may be asking again precisely because the middle was elided.
    pub(super) files: HashMap<PathBuf, Vec<(u64, u64, bool)>>,
}

impl ReadLedger {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    pub(super) fn observe(&mut self, call: &ToolCall, cwd: &Path) -> Option<String> {
        if !self.enabled || call.function.name != "exec_command" {
            return None;
        }
        let args: Value = serde_json::from_str(&call.function.arguments).ok()?;
        if !command_is_parallel_readonly(&args, cwd) {
            return None;
        }
        let command = args
            .get("cmd")
            .or_else(|| args.get("command"))
            .and_then(Value::as_str)?;
        let read = parse_file_read(command, cwd)?;
        let ranges = self.files.entry(read.path.clone()).or_default();
        // A prior read whose output was truncated cannot satisfy this one: the
        // model may be retrying for the elided middle.
        if ranges
            .iter()
            .any(|(start, end, truncated)| !*truncated && *start <= read.start && read.end <= *end)
        {
            return Some(format!(
                "already read {} lines {}-{} in this turn and the file has not changed since; \
                 reuse that result. Patch the change, read only the part you have not seen, or \
                 state the exact blocker. Do not repeat a covered range.",
                read.path.display(),
                read.start,
                read.end
            ));
        }
        insert_range(ranges, read.start, read.end);
        None
    }

    /// Remember that the output of a covered read was truncated, so a repeat
    /// is allowed instead of deadlocking the model against its own ledger.
    pub(super) fn mark_truncated(&mut self, call: &ToolCall, cwd: &Path) {
        if !self.enabled || call.function.name != "exec_command" {
            return;
        }
        let Some(read) = serde_json::from_str::<Value>(&call.function.arguments)
            .ok()
            .and_then(|args| {
                let command = args
                    .get("cmd")
                    .or_else(|| args.get("command"))
                    .and_then(Value::as_str)?;
                command_is_parallel_readonly(&args, cwd)
                    .then(|| parse_file_read(command, cwd))
                    .flatten()
            })
        else {
            return;
        };
        if let Some(ranges) = self.files.get_mut(&read.path) {
            for entry in ranges.iter_mut() {
                if entry.0 <= read.start && read.end <= entry.1 {
                    entry.2 = true;
                }
            }
        }
    }

    pub(super) fn reset(&mut self) {
        self.files.clear();
    }
}

pub(super) const SED_MARKER: &str = "sed -n";

/// One `sed -n 'a,bp'` view of a file, resolved to an absolute path.
pub(super) struct FileRead {
    pub(super) path: PathBuf,
    pub(super) start: u64,
    pub(super) end: u64,
}

pub(super) fn parse_file_read(command: &str, cwd: &Path) -> Option<FileRead> {
    let (base, command) = strip_cd(command, cwd);
    let (start, end, sed_at, after_quote) = line_range(command)?;
    if start == 0 || end < start {
        return None;
    }
    let raw = match command[..sed_at].rfind('|') {
        // `nl -ba file | sed -n 'a,bp'`: the viewed file is the last word of
        // the left-hand command.
        Some(pipe) => last_shell_word(&command[..pipe]),
        // `sed -n 'a,bp' file`: the operand follows the quoted range.
        None => first_shell_word(&command[after_quote..]),
    }?;
    let path = Path::new(raw);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    // Only guard files that resolve; a path the daemon cannot see has nothing
    // to compare against.
    let path = fs::canonicalize(path).ok()?;
    Some(FileRead { path, start, end })
}

pub(super) fn strip_cd<'a>(command: &'a str, cwd: &Path) -> (PathBuf, &'a str) {
    let command = command.trim();
    if let Some(rest) = command.strip_prefix("cd ") {
        if let Some((dir, tail)) = rest.split_once("&&") {
            let dir = dir.trim().trim_matches(|ch| ch == '\'' || ch == '"');
            let dir = Path::new(dir);
            let base = if dir.is_absolute() {
                dir.to_path_buf()
            } else {
                cwd.join(dir)
            };
            return (base, tail.trim());
        }
    }
    (cwd.to_path_buf(), command)
}

/// Parse the first `sed -n 'A,Bp'`, returning the range plus the offsets needed
/// to find the viewed file. Returns `None` for address expressions such as
/// `$`, `;`, or a missing end so only simple numeric ranges are tracked.
pub(super) fn line_range(command: &str) -> Option<(u64, u64, usize, usize)> {
    let at = command.find(SED_MARKER)?;
    let rest = &command[at + SED_MARKER.len()..];
    let quote_at = rest.find(['\'', '"'])?;
    let quote = rest.as_bytes()[quote_at];
    let body_start = quote_at + 1;
    let body_len = rest[body_start..].find(quote as char)?;
    let body = &rest[body_start..body_start + body_len];
    let (first, last) = body.strip_suffix('p')?.split_once(',')?;
    if first.contains([';', '$', ' ', '/']) || last.contains([';', '$', ' ', '/']) {
        return None;
    }
    let end_at = at + SED_MARKER.len() + body_start + body_len + 1;
    Some((first.parse().ok()?, last.parse().ok()?, at, end_at))
}

pub(super) fn first_shell_word(text: &str) -> Option<&str> {
    text.split_whitespace().find_map(shell_word)
}

pub(super) fn last_shell_word(text: &str) -> Option<&str> {
    text.split_whitespace().rev().find_map(shell_word)
}

pub(super) fn shell_word(token: &str) -> Option<&str> {
    let token = token.trim_matches(|ch| ch == '\'' || ch == '"');
    if token.is_empty()
        || token.starts_with('-')
        || token.starts_with('&')
        || token.contains(['|', '>', '<', ';', '$', '`'])
    {
        return None;
    }
    Some(token)
}

pub(super) fn insert_range(ranges: &mut Vec<(u64, u64, bool)>, start: u64, end: u64) {
    ranges.push((start, end, false));
    ranges.sort_unstable_by_key(|(start, end, _)| (*start, *end));
    let mut merged: Vec<(u64, u64, bool)> = Vec::with_capacity(ranges.len());
    for &(start, end, truncated) in ranges.iter() {
        if let Some(last) = merged.last_mut() {
            if start <= last.1.saturating_add(1) {
                last.1 = last.1.max(end);
                // A merged range is fully known only when neither half was
                // truncated; otherwise the union still has an unseen middle.
                last.2 |= truncated;
                continue;
            }
        }
        merged.push((start, end, truncated));
    }
    *ranges = merged;
}

/// Pressure ramps up with consecutive read-only calls and with time spent
/// without an edit. It never ends the turn: the model finishes when it returns
/// no tool calls, and the user can cancel at any time.
pub(super) const PRESSURE_CALLS_1: u32 = 6;
pub(super) const PRESSURE_CALLS_2: u32 = 12;
pub(super) const PRESSURE_CALLS_3: u32 = 20;
pub(super) const PRESSURE_CALLS_4: u32 = 32;
pub(super) const PRESSURE_TIME_1: Duration = Duration::from_secs(90);
pub(super) const PRESSURE_TIME_2: Duration = Duration::from_secs(3 * 60);
pub(super) const PRESSURE_TIME_3: Duration = Duration::from_secs(6 * 60);
pub(super) const PRESSURE_TIME_4: Duration = Duration::from_secs(10 * 60);
pub(super) const PRESSURE_REPEAT_1: u32 = 3;
pub(super) const PRESSURE_REPEAT_2: u32 = 4;
pub(super) const PRESSURE_REPEAT_3: u32 = 6;
pub(super) const PRESSURE_REPEAT_4: u32 = 8;
/// At the top level, repeat the notice after this many extra calls so a long
/// inspection streak stays visible even if compaction trims older messages.
pub(super) const PRESSURE_REEMIT_CALLS: u32 = 16;

/// Arguments in a stable form, so key order and stray whitespace do not make
/// two identical calls look different.
pub(super) fn canonical_arguments(raw: &str) -> String {
    match serde_json::from_str::<Value>(raw) {
        // `serde_json::Value` keeps object keys in a sorted map, so this
        // normalizes order and spacing.
        Ok(value) => value.to_string(),
        Err(_) => raw.trim().to_string(),
    }
}

/// One call's stable identity: name plus canonical arguments. Call ids change
/// every round, so they are excluded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CallSignature {
    pub(super) tool: String,
    pub(super) arguments: String,
}

impl CallSignature {
    pub(super) fn of(call: &ToolCall) -> Self {
        Self {
            tool: call.function.name.clone(),
            arguments: canonical_arguments(&call.function.arguments),
        }
    }

    /// One-line rendering for a notice. Arguments can hold a whole patch or
    /// command, so cap the length.
    pub(super) fn describe(&self) -> String {
        let arguments = self.arguments.replace('\n', " ");
        format!(
            "`{}` {}",
            eix_core::truncate_ellipsis(&self.tool, 60),
            eix_core::truncate_ellipsis(arguments.trim(), 160)
        )
    }
}

/// Read-only pressure level for the current streak. Zero means "no notice yet".
/// The highest matching signal wins, so a repeated call can escalate faster
/// than the call count alone.
pub(super) fn pressure_level(calls: u32, elapsed: Duration, repeat: u32) -> u8 {
    if calls >= PRESSURE_CALLS_4 || elapsed >= PRESSURE_TIME_4 || repeat >= PRESSURE_REPEAT_4 {
        4
    } else if calls >= PRESSURE_CALLS_3 || elapsed >= PRESSURE_TIME_3 || repeat >= PRESSURE_REPEAT_3
    {
        3
    } else if calls >= PRESSURE_CALLS_2 || elapsed >= PRESSURE_TIME_2 || repeat >= PRESSURE_REPEAT_2
    {
        2
    } else if calls >= PRESSURE_CALLS_1 || elapsed >= PRESSURE_TIME_1 || repeat >= PRESSURE_REPEAT_1
    {
        1
    } else {
        0
    }
}

pub(super) fn human_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs >= 3600 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

pub(super) fn pressure_notice(
    level: u8,
    calls: u32,
    elapsed: Duration,
    what: &CallSignature,
    repeat: u32,
) -> String {
    let elapsed = human_elapsed(elapsed);
    let repeat = if repeat >= PRESSURE_REPEAT_1 {
        format!(
            "Doom loop: {} has repeated {repeat} times in a row. Repeating it again will \
             not produce new information. ",
            what.describe()
        )
    } else {
        String::new()
    };
    let body = match level {
        1 => format!(
            "Inspection check: {calls} read-only calls over {elapsed} since the last edit. \
             Inspection is not progress. Make the smallest correct change with `apply_patch` \
             now, then verify; if this is a read-only request, answer with what you have."
        ),
        2 => format!(
            "Inspection pressure: {calls} read-only calls over {elapsed} without an edit. \
             The user asked for work, not a survey. Stop gathering context you do not need \
             and make the smallest correct change now, or state the exact blocker."
        ),
        3 => format!(
            "Inspection pressure (high): {calls} read-only calls over {elapsed} without a \
             workspace change. More reading is very unlikely to change the decision. Edit \
             now, or state the exact blocker and finish."
        ),
        _ => format!(
            "Inspection pressure (critical): {calls} read-only calls over {elapsed} without \
             a workspace change. Do not issue another read-only call unless it is strictly \
             required for the next edit. Make the change now, or report the exact blocker \
             and finish."
        ),
    };
    format!("{repeat}{body}")
}

/// Counts consecutive read-only work and the time since the last edit, then
/// emits one escalating notice per level.
///
/// There is deliberately no hard cap: a turn ends only when the model returns
/// no tool calls or the user cancels. Identical calls are folded into the same
/// pressure counter instead of a separate detector, so a repeated command
/// accelerates the notice level without adding another code path.
pub(super) struct InspectionGuard {
    pub(super) calls: u32,
    pub(super) since: Instant,
    pub(super) last_call: Option<(CallSignature, u32)>,
    pub(super) emitted_level: u8,
    pub(super) emitted_at: u32,
}

impl Default for InspectionGuard {
    fn default() -> Self {
        Self {
            calls: 0,
            since: Instant::now(),
            last_call: None,
            emitted_level: 0,
            emitted_at: 0,
        }
    }
}

impl InspectionGuard {
    pub(super) fn observe(&mut self, calls: &[ToolCall], cwd: &Path) -> Option<String> {
        if calls.is_empty() {
            return None;
        }
        if calls.iter().any(|call| call_produces_change(call, cwd)) {
            *self = Self::default();
            return None;
        }

        let inspected = calls
            .iter()
            .filter(|call| call_is_inspection(call, cwd))
            .count() as u32;
        self.calls = self.calls.saturating_add(inspected);

        // Track the longest consecutive identical call, including repeats
        // inside one batch. A different call resets that streak.
        let mut repeated = (CallSignature::of(&calls[0]), 0);
        for call in calls {
            let signature = CallSignature::of(call);
            let count = match &self.last_call {
                Some((last, count)) if last == &signature => count.saturating_add(1),
                _ => 1,
            };
            self.last_call = Some((signature.clone(), count));
            if count > repeated.1 {
                repeated = (signature, count);
            }
        }

        let elapsed = self.since.elapsed();
        let level = pressure_level(self.calls, elapsed, repeated.1);
        let reemit =
            level == 4 && self.calls >= self.emitted_at.saturating_add(PRESSURE_REEMIT_CALLS);
        if level <= self.emitted_level && !reemit {
            return None;
        }
        self.emitted_level = level;
        self.emitted_at = self.calls;
        Some(pressure_notice(
            level,
            self.calls,
            elapsed,
            &repeated.0,
            repeated.1,
        ))
    }
}

pub(super) fn command_of(call: &ToolCall) -> Option<String> {
    let args: Value = serde_json::from_str(&call.function.arguments).ok()?;
    args.get("cmd")
        .or_else(|| args.get("command"))
        .and_then(Value::as_str)
        .filter(|command| !command.trim().is_empty())
        .map(str::to_owned)
}

/// A call that changes the workspace resets the read-only streak. Shell edits
/// count too, so a model that uses `python` or `cargo fmt` is not nagged.
/// `ExecUnknown` does not count: an unproven command (for example `rg` with a
/// brace-expanded path list) is not evidence that an edit happened.
pub(super) fn call_produces_change(call: &ToolCall, cwd: &Path) -> bool {
    match call.function.name.as_str() {
        "apply_patch" | "ready" | "memory" => true,
        "write_stdin" => serde_json::from_str::<Value>(&call.function.arguments)
            .ok()
            .and_then(|args| args.get("chars").and_then(Value::as_str).map(str::to_owned))
            .is_some_and(|chars| !chars.is_empty()),
        "exec_command" => command_of(call)
            .is_some_and(|cmd| assess_command(&cmd, cwd).definitely_mutates_workspace()),
        _ => false,
    }
}

/// Read-only tools that inform an edit but cannot make one. `update_plan`,
/// `use_skill`, and unproven shell commands are neutral: they neither count as
/// inspection nor reset the streak.
pub(super) fn call_is_inspection(call: &ToolCall, cwd: &Path) -> bool {
    match call.function.name.as_str() {
        "view_image" | "lsp_diagnostics" | "web_fetch" | "web_search" | "mcp_read_resource"
        | "spawn_agent" => true,
        "exec_command" => serde_json::from_str::<Value>(&call.function.arguments)
            .ok()
            .is_some_and(|args| command_is_parallel_readonly(&args, cwd)),
        _ => false,
    }
}

/// Read one newline-delimited frame into `buf`, without allocating more than
/// `max` bytes before the delimiter is found. `buf` is reused by the caller.
pub(super) async fn read_frame<R>(reader: &mut R, buf: &mut Vec<u8>, max: usize) -> io::Result<bool>
where
    R: AsyncBufRead + Unpin,
{
    buf.clear();
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(!buf.is_empty());
        }
        let (take, newline) = match chunk.iter().position(|byte| *byte == b'\n') {
            Some(index) => (index + 1, true),
            None => (chunk.len(), false),
        };
        if buf.len().saturating_add(take) > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request frame exceeds the size limit",
            ));
        }
        buf.extend_from_slice(&chunk[..take]);
        reader.consume(take);
        if newline {
            break;
        }
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    Ok(true)
}

pub(super) async fn write_loop<W>(mut write: W, mut rx: mpsc::Receiver<ServerMessage>)
where
    W: AsyncWrite + Unpin,
{
    while let Some(message) = rx.recv().await {
        let mut bytes = match serde_json::to_vec(&message) {
            Ok(bytes) => bytes,
            Err(_) => continue,
        };
        bytes.push(b'\n');
        let write = async {
            write.write_all(&bytes).await?;
            write.flush().await
        };
        if !matches!(tokio::time::timeout(WRITE_TIMEOUT, write).await, Ok(Ok(()))) {
            break;
        }
    }
}
