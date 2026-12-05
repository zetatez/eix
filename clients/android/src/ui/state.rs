//! Connection, list, selection and transcript state.
//!
//! No egui, no network and no Android types live here: the whole file compiles
//! and runs on a plain host, which is what makes it testable before the crate
//! manifest and toolchain exist.

/// Where the socket client stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connection {
    Disconnected,
    Connecting,
    Ready,
    Failed,
}

/// One row of the session picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRow {
    pub id: String,
    pub title: String,
    /// `running`, `queued`, `idle`, … as the daemon reported it. `None` when
    /// the field was absent, which the row shows as "unknown" instead of
    /// inventing a state.
    pub status: Option<String>,
    /// The session's pinned model, when the daemon reported one.
    pub model: Option<String>,
}

impl SessionRow {
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        let id = id.into();
        let title = title.into();
        // A session without a title still needs a clickable label.
        let title = if title.trim().is_empty() {
            id.clone()
        } else {
            title
        };
        Self {
            id,
            title,
            status: None,
            model: None,
        }
    }

    /// Attach the daemon-reported state to an already built row.
    pub fn with_state(mut self, status: Option<String>, model: Option<String>) -> Self {
        self.status = status;
        self.model = model;
        self
    }

    /// One word for the row badge: the daemon's own status, or "unknown".
    pub fn state_label(&self) -> &str {
        self.status.as_deref().unwrap_or("unknown")
    }

    /// Whether this row says a turn is running or queued.
    pub fn is_running(&self) -> bool {
        matches!(self.status.as_deref(), Some("running") | Some("queued"))
    }
}

/// One transcript line.
///
/// `Clone` is written out rather than derived so a test can prove the render
/// path borrows rows instead of copying them: a long thread carries base64
/// image bytes, and one copy per frame was the biggest allocation in the loop.
#[derive(Debug, PartialEq, Eq)]
pub struct MessageRow {
    pub role: String,
    pub text: String,
    /// Images attached to this row, as the daemon named them.
    pub images: Vec<crate::media::Attachment>,
}

/// How many times a `MessageRow` has been cloned in this test binary.
#[cfg(test)]
static MESSAGE_CLONES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
pub(crate) fn message_clone_count() -> usize {
    MESSAGE_CLONES.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn reset_message_clone_count() {
    MESSAGE_CLONES.store(0, std::sync::atomic::Ordering::Relaxed);
}

impl Clone for MessageRow {
    fn clone(&self) -> Self {
        #[cfg(test)]
        MESSAGE_CLONES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self {
            role: self.role.clone(),
            text: self.text.clone(),
            images: self.images.clone(),
        }
    }
}

impl MessageRow {
    pub fn new(role: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            text: text.into(),
            images: Vec::new(),
        }
    }

    pub fn with_images(mut self, images: Vec<crate::media::Attachment>) -> Self {
        self.images = images;
        self
    }

    pub fn from_user(&self) -> bool {
        self.role.eq_ignore_ascii_case("user")
    }
}

/// How long automatic refreshes must be apart. There is no timer: this only
/// bounds a *second* automatic request, for example after a reconnect lands on
/// a screen the user just resumed.
pub const MIN_AUTO_REFRESH_MS: u64 = 15_000;

#[derive(Debug)]
pub struct AppState {
    connection: Connection,
    endpoint: String,
    /// Memory only. Never written to settings, the saved-instance bundle or a
    /// log line; `masked_token` is the only form allowed on screen.
    token: String,
    sessions: Vec<SessionRow>,
    selected: Option<usize>,
    messages: Vec<MessageRow>,
    draft: String,
    status: String,
    error: Option<String>,
    loading_sessions: bool,
    loading_thread: bool,
    sending: bool,
    /// Identifies the answer the UI is waiting for. A reply carrying an older
    /// generation is dropped instead of overwriting newer state.
    generation: u64,
    /// Bumped whenever `messages` changes, so the transcript rebuilds its math
    /// grids and image jobs once per thread instead of once per frame.
    thread_rev: u64,
    /// Bumped when `messages` is *replaced* or cleared, as opposed to appended.
    ///
    /// The renderer keeps per-message caches (math grids, attachment jobs) that
    /// stay valid across an append; only a replace or a switch invalidates
    /// them. Keying on the revision alone would re-parse the whole transcript
    /// every 900 ms while a reply streams in.
    thread_epoch: u64,
    last_auto_refresh_ms: Option<u64>,
    /// Approvals the daemon is waiting on, newest last. Cleared on a switch:
    /// a card belongs to the thread that raised it.
    approvals: Vec<crate::remote::ApprovalCard>,
    /// The blocking question, if the model asked one.
    input: Option<crate::remote::InputCard>,
    /// Ids already answered, so a replayed event cannot ask twice.
    settled: Vec<String>,
    /// Why the last card action failed, or that a card went stale.
    card_note: Option<String>,
    /// Models the daemon offered, for the picker. Not persisted.
    models: Vec<crate::remote::ModelOption>,
    /// A `prompt.cancel` is in flight for the open thread.
    cancelling: bool,
    /// A `session.create` is in flight.
    creating: bool,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            connection: Connection::Disconnected,
            endpoint: String::new(),
            token: String::new(),
            sessions: Vec::new(),
            selected: None,
            messages: Vec::new(),
            draft: String::new(),
            status: "not connected".to_string(),
            error: None,
            loading_sessions: false,
            loading_thread: false,
            sending: false,
            generation: 0,
            thread_rev: 0,
            thread_epoch: 0,
            last_auto_refresh_ms: None,
            approvals: Vec::new(),
            input: None,
            settled: Vec::new(),
            card_note: None,
            models: Vec::new(),
            cancelling: false,
            creating: false,
        }
    }
}

impl AppState {
    pub fn connection(&self) -> Connection {
        self.connection
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// The only representation of the credential the UI may print.
    pub fn masked_token(&self) -> String {
        mask(&self.token)
    }

    pub fn has_credentials(&self) -> bool {
        !self.endpoint.trim().is_empty() && !self.token.is_empty()
    }

    /// Re-hand the stored token for `endpoint`, but only when it was typed
    /// for that same endpoint. A token entered for an HTTPS host must never be
    /// sent to loopback, so equality is required rather than "a token exists".
    pub fn reuse(&mut self, endpoint: &str) -> Option<(String, String)> {
        if self.endpoint != endpoint.trim() || self.token.is_empty() {
            return None;
        }
        self.connection = Connection::Connecting;
        self.error = None;
        self.status = "connecting…".to_string();
        Some((self.endpoint.clone(), self.token.clone()))
    }

    /// The in-memory token that belongs to `endpoint`, if any.
    ///
    /// Read-only on purpose: probing a saved host must not move the connection
    /// state. A token is scoped to the address it was typed for, so a different
    /// host always comes back empty.
    pub fn buffered_token(&self, endpoint: &str) -> Option<String> {
        (self.endpoint == endpoint.trim() && !self.token.is_empty()).then(|| self.token.clone())
    }

    /// Keep the new credentials in memory. Returns the pair so the caller can
    /// hand it to the worker; the state itself never exposes them unmasked.
    pub fn begin_connect(&mut self, endpoint: &str, token: &str) -> Option<(String, String)> {
        let endpoint = endpoint.trim().to_string();
        if endpoint.is_empty() || token.is_empty() {
            self.error = Some("an address and a token are required".to_string());
            return None;
        }
        // A card, a question or a transcript belongs to the connection that
        // raised it. Moving to another host must not leave the old one's state
        // on screen where a tap could answer it against the new server.
        if self.endpoint != endpoint {
            self.approvals.clear();
            self.input = None;
            self.settled.clear();
            self.card_note = None;
            self.messages.clear();
            self.thread_rev = self.thread_rev.wrapping_add(1);
            self.thread_epoch = self.thread_epoch.wrapping_add(1);
        }
        self.endpoint = endpoint.clone();
        self.token = token.to_string();
        self.connection = Connection::Connecting;
        self.error = None;
        self.status = "connecting…".to_string();
        Some((endpoint, token.to_string()))
    }

    pub fn connected(&mut self) {
        self.connection = Connection::Ready;
        self.error = None;
        self.status = "connected".to_string();
    }

    pub fn failed(&mut self, message: impl Into<String>) {
        self.connection = Connection::Failed;
        let message = message.into();
        self.status = message.clone();
        self.error = Some(message);
        self.loading_sessions = false;
        self.loading_thread = false;
        self.sending = false;
    }

    /// Drop the connection: clear the credential, keep the list so a reconnect
    /// can show the last known threads instead of a blank rail.
    pub fn disconnected(&mut self) {
        self.connection = Connection::Disconnected;
        self.token.clear();
        self.status = "disconnected".to_string();
        self.sending = false;
        self.loading_thread = false;
        self.loading_sessions = false;
        // A card belongs to the socket that raised it. Leaving one on screen
        // after the socket is gone invites a tap that can only fail, and on a
        // switch to another host it would answer the wrong server.
        self.approvals.clear();
        self.input = None;
        self.settled.clear();
        self.card_note = None;
        // Every reply still in flight belongs to the socket that just went
        // away. Bumping here means a caller cannot forget to invalidate them.
        self.issue();
    }

    pub fn sessions(&self) -> &[SessionRow] {
        &self.sessions
    }

    pub fn selected_index(&self) -> Option<usize> {
        self.selected
    }

    pub fn selected(&self) -> Option<&SessionRow> {
        self.selected.and_then(|index| self.sessions.get(index))
    }

    pub fn select(&mut self, index: usize) -> bool {
        if index >= self.sessions.len() {
            return false;
        }
        if self.selected == Some(index) {
            return false;
        }
        self.selected = Some(index);
        self.messages.clear();
        // A card is a prompt from one thread; carrying it across a switch would
        // let a tap answer the wrong session.
        self.approvals.clear();
        self.input = None;
        self.card_note = None;
        self.settled.clear();
        self.thread_rev = self.thread_rev.wrapping_add(1);
        self.thread_epoch = self.thread_epoch.wrapping_add(1);
        self.error = None;
        true
    }

    /// Step the selection with a D-pad. Wraps at both ends so a held direction
    /// never pins the rail to one edge.
    pub fn step_selection(&mut self, delta: isize) -> bool {
        if self.sessions.is_empty() {
            return false;
        }
        let count = self.sessions.len() as isize;
        let current = self.selected.map(|index| index as isize).unwrap_or(-1);
        let next = ((current + delta) % count + count) % count;
        self.select(next as usize)
    }

    pub fn messages(&self) -> &[MessageRow] {
        &self.messages
    }

    /// The open session id, for keying image jobs and pruning them on a switch.
    pub fn session_id(&self) -> Option<String> {
        self.selected().map(|row| row.id.clone())
    }

    /// Changes only when the message list does.
    pub fn thread_rev(&self) -> u64 {
        self.thread_rev
    }

    /// Changes only when the message list was replaced or cleared.
    pub fn thread_epoch(&self) -> u64 {
        self.thread_epoch
    }

    pub fn draft(&self) -> &str {
        &self.draft
    }

    pub fn set_draft(&mut self, text: impl Into<String>) {
        self.draft = text.into();
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    /// Replace the status line without touching the connection state.
    ///
    /// Used for a purely local note — "chose profile X", say — which must not
    /// be mistaken for the transport's own status.
    pub fn set_status(&mut self, status: impl Into<String>) {
        self.status = status.into();
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn busy(&self) -> bool {
        self.loading_sessions || self.loading_thread || self.sending
    }

    pub fn sending(&self) -> bool {
        self.sending
    }

    /// Next generation number for a request issued now.
    pub fn issue(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// True when a reply for `issued` still belongs to the current request.
    pub fn is_current(&self, issued: u64) -> bool {
        issued == self.generation
    }

    pub fn begin_refresh(&mut self) {
        self.loading_sessions = true;
        self.error = None;
    }

    /// Apply a session list. An auto refresh is throttled by the caller; this
    /// only keeps the selection valid.
    pub fn apply_sessions(&mut self, issued: u64, rows: Vec<SessionRow>) {
        if !self.is_current(issued) {
            return;
        }
        let open = self.selected().map(|row| row.id.clone());
        self.sessions = rows;
        self.loading_sessions = false;
        self.error = None;
        self.selected = open
            .and_then(|id| self.sessions.iter().position(|row| row.id == id))
            .or_else(|| (!self.sessions.is_empty()).then_some(0));
        if self.selected.is_some() {
            self.messages.clear();
            self.thread_rev = self.thread_rev.wrapping_add(1);
            self.thread_epoch = self.thread_epoch.wrapping_add(1);
        }
        self.status = format!("{} thread(s)", self.sessions.len());
    }

    pub fn sessions_failed(&mut self, issued: u64, message: impl Into<String>) {
        if !self.is_current(issued) {
            return;
        }
        self.loading_sessions = false;
        let message = message.into();
        self.status = message.clone();
        self.error = Some(message);
    }

    pub fn begin_load(&mut self) {
        self.loading_thread = true;
        self.error = None;
    }

    pub fn apply_thread(&mut self, issued: u64, rows: Vec<MessageRow>) {
        if !self.is_current(issued) {
            return;
        }
        self.messages = rows;
        self.thread_rev = self.thread_rev.wrapping_add(1);
        self.thread_epoch = self.thread_epoch.wrapping_add(1);
        self.loading_thread = false;
        self.error = None;
    }

    /// Append turns that arrived after the last read.
    ///
    /// Bumps the thread revision only when something was actually added, so an
    /// idle poll does not re-measure every formula in a long transcript.
    pub fn push_messages(&mut self, rows: Vec<MessageRow>) {
        if rows.is_empty() {
            return;
        }
        self.messages.extend(rows);
        self.thread_rev = self.thread_rev.wrapping_add(1);
        self.loading_thread = false;
    }

    pub fn thread_failed(&mut self, issued: u64, message: impl Into<String>) {
        if !self.is_current(issued) {
            return;
        }
        self.loading_thread = false;
        let message = message.into();
        self.status = message.clone();
        self.error = Some(message);
    }

    /// Append the user's line optimistically and take the draft.
    pub fn begin_send(&mut self) -> Option<(String, String)> {
        let id = self.selected()?.id.clone();
        let text = self.draft.trim().to_string();
        if text.is_empty() || self.sending {
            return None;
        }
        self.draft.clear();
        self.sending = true;
        self.error = None;
        self.messages.push(MessageRow::new("user", text.clone()));
        Some((id, text))
    }

    /// A send is finalised by the transport result alone. The reply is not
    /// gated on the request generation: a thread load or a selection change
    /// would make it stale and leave the composer stuck in "sending" with a
    /// dead button.
    /// A send was accepted. `queued` means a turn was already running and the
    /// daemon parked this prompt behind it, which the status line must say
    /// instead of claiming it started.
    pub fn sent(&mut self, outcome: crate::remote::SubmitOutcome) {
        self.sending = false;
        self.status = if outcome.queued {
            "queued behind the running turn".to_string()
        } else {
            "sent".to_string()
        };
        self.error = None;
    }

    /// Put the text back and drop the optimistic line so a retry does not show
    /// the prompt twice.
    pub fn send_failed(&mut self, message: impl Into<String>) {
        self.sending = false;
        if let Some(index) = self.messages.iter().rposition(|row| row.from_user()) {
            self.draft = self.messages.remove(index).text;
        }
        let message = message.into();
        self.status = message.clone();
        self.error = Some(message);
    }

    /// Whether the open thread says a turn is running or queued.
    pub fn open_is_running(&self) -> bool {
        self.selected().is_some_and(SessionRow::is_running)
    }

    /// One word for the open thread: the daemon's status, or "unknown".
    pub fn open_state_label(&self) -> &str {
        self.selected()
            .map(SessionRow::state_label)
            .unwrap_or("unknown")
    }

    /// The open thread's pinned model, when the daemon reported one.
    pub fn open_model(&self) -> Option<&str> {
        self.selected().and_then(|row| row.model.as_deref())
    }

    /// Begin a `prompt.cancel`. `None` when one is already in flight, so a
    /// double tap cannot send two.
    pub fn begin_cancel(&mut self) -> Option<String> {
        if self.cancelling {
            return None;
        }
        let id = self.selected()?.id.clone();
        self.cancelling = true;
        self.error = None;
        Some(id)
    }

    /// The turn stopped. The session now reads idle until the next list.
    pub fn cancelled(&mut self, stopped: bool) {
        self.cancelling = false;
        self.sending = false;
        if stopped {
            self.status = "stopped".to_string();
            self.set_open_status(Some("idle".to_string()));
            self.sending = false;
        } else {
            self.status = "nothing was running".to_string();
        }
        self.error = None;
    }

    pub fn cancel_failed(&mut self, message: impl Into<String>) {
        self.cancelling = false;
        let message = message.into();
        self.status = message.clone();
        self.error = Some(message);
    }

    pub fn cancelling(&self) -> bool {
        self.cancelling
    }

    /// Patch the open row's status without refetching the list.
    fn set_open_status(&mut self, status: Option<String>) {
        if let Some(index) = self.selected {
            if let Some(row) = self.sessions.get_mut(index) {
                row.status = status;
            }
        }
    }

    /// A `status_changed` event for the open thread: patch the row in place so
    /// the badge and title say running/queued/idle without a list round trip.
    pub fn apply_status(&mut self, status: String) {
        self.set_open_status(Some(status));
    }

    /// Begin a `session.create`. `None` when one is already in flight.
    pub fn begin_create(&mut self) -> bool {
        if self.creating {
            return false;
        }
        self.creating = true;
        self.error = None;
        true
    }

    /// The daemon created a thread: prepend it and open it.
    pub fn created(&mut self, row: SessionRow) {
        self.creating = false;
        self.error = None;
        let id = row.id.clone();
        self.sessions.insert(0, row);
        self.selected = Some(0);
        self.messages.clear();
        self.approvals.clear();
        self.input = None;
        self.settled.clear();
        self.thread_rev = self.thread_rev.wrapping_add(1);
        self.thread_epoch = self.thread_epoch.wrapping_add(1);
        self.status = format!("opened {id}");
    }

    pub fn create_failed(&mut self, message: impl Into<String>) {
        self.creating = false;
        let message = message.into();
        self.status = message.clone();
        self.error = Some(message);
    }

    pub fn creating(&self) -> bool {
        self.creating
    }

    pub fn set_models(&mut self, models: Vec<crate::remote::ModelOption>) {
        self.models = models;
    }

    pub fn models(&self) -> &[crate::remote::ModelOption] {
        &self.models
    }

    /// The new model was accepted: the open row reflects it at once, without
    /// waiting for the next poll.
    pub fn model_set(&mut self, model: Option<String>) {
        self.error = None;
        if let Some(index) = self.selected {
            if let Some(row) = self.sessions.get_mut(index) {
                row.model = model.clone();
            }
        }
        self.status = match model {
            Some(model) => format!("model: {model}"),
            None => "model: default".to_string(),
        };
    }

    pub fn model_failed(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.status = message.clone();
        self.error = Some(message);
    }

    /// Automatic refreshes are bounded: a second one inside the window is
    /// refused so a resume/reconnect pair cannot flood the daemon.
    pub fn try_auto_refresh(&mut self, now_ms: u64) -> bool {
        if let Some(last) = self.last_auto_refresh_ms {
            if now_ms.saturating_sub(last) < MIN_AUTO_REFRESH_MS {
                return false;
            }
        }
        self.last_auto_refresh_ms = Some(now_ms);
        true
    }

    /// The approval the daemon is waiting on, newest first.
    pub fn approvals(&self) -> &[crate::remote::ApprovalCard] {
        &self.approvals
    }

    pub fn input(&self) -> Option<&crate::remote::InputCard> {
        self.input.as_ref()
    }

    /// A stale answer, a failed send, or nothing.
    pub fn card_note(&self) -> Option<&str> {
        self.card_note.as_deref()
    }

    pub fn is_settled(&self, id: &str) -> bool {
        self.settled.iter().any(|seen| seen == id)
    }

    /// Record an id as answered. Bounded: only the newest 64 are kept, since a
    /// replayed card older than that cannot still be pending.
    fn settle(&mut self, id: &str) {
        if !self.is_settled(id) {
            self.settled.push(id.to_string());
            if self.settled.len() > 64 {
                self.settled.remove(0);
            }
        }
    }

    /// A fresh approval arrived. A replayed event for an id already answered is
    /// ignored, so the card cannot come back to life.
    pub fn push_approval(&mut self, card: crate::remote::ApprovalCard) {
        if self.is_settled(&card.approval_id) {
            return;
        }
        if let Some(existing) = self
            .approvals
            .iter_mut()
            .find(|held| held.approval_id == card.approval_id)
        {
            // A repeat of the same card only refreshes it in place.
            *existing = card;
            return;
        }
        self.approvals
            .retain(|held| held.approval_id != card.approval_id);
        self.approvals.push(card);
    }

    pub fn push_input(&mut self, card: crate::remote::InputCard) {
        if self.is_settled(&card.input_id) {
            return;
        }
        self.input = Some(card);
    }

    /// The daemon says this approval is settled elsewhere: drop it for good.
    pub fn resolve_approval(&mut self, approval_id: &str) {
        self.settle(approval_id);
        self.approvals
            .retain(|held| held.approval_id != approval_id);
    }

    pub fn resolve_input(&mut self, input_id: &str) {
        self.settle(input_id);
        if self
            .input
            .as_ref()
            .is_some_and(|card| card.input_id == input_id)
        {
            self.input = None;
        }
    }

    /// The user's answer was accepted.
    pub fn retire_approval(&mut self, approval_id: &str) {
        self.card_note = None;
        self.resolve_approval(approval_id);
    }

    /// The daemon no longer has that card: mark it stale and drop it.
    pub fn retire_approval_stale(&mut self, approval_id: &str) {
        self.card_note = Some("that approval is no longer pending".to_string());
        self.resolve_approval(approval_id);
    }

    pub fn approval_failed(&mut self, approval_id: &str, message: impl Into<String>) {
        // Keep the card: the user must be able to try again.
        let message = message.into();
        self.card_note = Some(message.clone());
        self.status = message;
        let _ = approval_id;
    }

    pub fn retire_input(&mut self, input_id: &str) {
        self.card_note = None;
        self.resolve_input(input_id);
    }

    pub fn retire_input_stale(&mut self, input_id: &str) {
        self.card_note = Some("that question is no longer pending".to_string());
        self.resolve_input(input_id);
    }

    pub fn input_failed(&mut self, input_id: &str, message: impl Into<String>) {
        let message = message.into();
        self.card_note = Some(message.clone());
        self.status = message;
        let _ = input_id;
    }

    #[cfg(test)]
    pub(crate) fn set_token_for_test(&mut self, token: &str) {
        self.token = token.to_string();
    }
}

/// Show only the last four characters; short secrets stay fully hidden rather
/// than half revealed.
pub fn mask(token: &str) -> String {
    if token.is_empty() {
        return String::new();
    }
    if token.chars().count() < 8 {
        return "••••".to_string();
    }
    let tail: String = token
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("••••{tail}")
}

#[cfg(test)]
mod tests {
    use super::{mask, AppState, Connection, MessageRow, SessionRow, MIN_AUTO_REFRESH_MS};

    fn rows(ids: &[(&str, &str)]) -> Vec<SessionRow> {
        ids.iter()
            .map(|(id, title)| SessionRow::new(*id, *title))
            .collect()
    }

    #[test]
    fn a_session_without_a_title_falls_back_to_its_id() {
        let row = SessionRow::new("s1", "  ");
        assert_eq!(row.title, "s1");
    }

    #[test]
    fn the_selection_survives_a_refresh_that_still_lists_it() {
        let mut state = AppState::default();
        let issued = state.issue();
        state.apply_sessions(issued, rows(&[("a", "A"), ("b", "B")]));
        assert_eq!(state.selected().map(|row| row.id.as_str()), Some("a"));

        assert!(state.select(1));
        let issued = state.issue();
        state.apply_sessions(issued, rows(&[("b", "B"), ("c", "C")]));
        assert_eq!(state.selected().map(|row| row.id.as_str()), Some("b"));
    }

    #[test]
    fn a_refresh_that_drops_the_open_thread_reselects_the_first_row() {
        let mut state = AppState::default();
        let issued = state.issue();
        state.apply_sessions(issued, rows(&[("a", "A"), ("b", "B")]));
        state.select(1);

        let issued = state.issue();
        state.apply_sessions(issued, rows(&[("a", "A")]));
        assert_eq!(state.selected().map(|row| row.id.as_str()), Some("a"));
        assert!(state.messages().is_empty(), "the old transcript is gone");
    }

    #[test]
    fn a_stale_reply_never_overwrites_newer_state() {
        let mut state = AppState::default();
        let stale = state.issue();
        let fresh = state.issue();
        assert!(fresh > stale);

        state.apply_sessions(fresh, rows(&[("b", "B")]));
        state.apply_sessions(stale, rows(&[("z", "Z")]));
        assert_eq!(state.sessions().len(), 1);
        assert_eq!(state.sessions()[0].id, "b");
    }

    #[test]
    fn the_token_is_masked_to_its_last_four_characters() {
        assert_eq!(mask(""), "");
        assert_eq!(mask("short"), "••••");
        assert_eq!(mask("abcdefghijkl"), "••••ijkl");

        let mut state = AppState::default();
        state.set_token_for_test("abcdefghijkl");
        assert_eq!(state.masked_token(), "••••ijkl");
        assert!(!state.masked_token().contains("abcdefgh"));
    }

    #[test]
    fn a_failed_send_restores_the_draft_and_drops_the_optimistic_line() {
        let mut state = AppState::default();
        let issued = state.issue();
        state.apply_sessions(issued, rows(&[("a", "A")]));
        state.set_draft("hello there");

        let (id, text) = state.begin_send().expect("a send");
        assert_eq!(id, "a");
        assert_eq!(text, "hello there");
        assert_eq!(state.messages().len(), 1);
        assert!(state.draft().is_empty());

        state.send_failed("offline");
        assert!(state.messages().is_empty());
        assert_eq!(state.draft(), "hello there");
        assert_eq!(state.error(), Some("offline"));
    }

    #[test]
    fn a_thread_load_replaces_the_messages() {
        let mut state = AppState::default();
        let issued = state.issue();
        state.apply_sessions(issued, rows(&[("a", "A")]));
        state.begin_load();
        let issued = state.generation();
        state.apply_thread(
            issued,
            vec![
                MessageRow::new("user", "hi"),
                MessageRow::new("assistant", "hello"),
            ],
        );
        assert_eq!(state.messages().len(), 2);
        assert!(!state.busy());
    }

    #[test]
    fn the_dpad_wraps_at_both_ends() {
        let mut state = AppState::default();
        let issued = state.issue();
        state.apply_sessions(issued, rows(&[("a", "A"), ("b", "B"), ("c", "C")]));

        assert!(state.step_selection(-1));
        assert_eq!(state.selected().map(|row| row.id.as_str()), Some("c"));
        assert!(state.step_selection(1));
        assert_eq!(state.selected().map(|row| row.id.as_str()), Some("a"));
    }

    #[test]
    fn automatic_refreshes_are_throttled_but_the_first_is_allowed() {
        let mut state = AppState::default();
        assert!(state.try_auto_refresh(1_000));
        assert!(!state.try_auto_refresh(1_000 + MIN_AUTO_REFRESH_MS - 1));
        assert!(state.try_auto_refresh(1_000 + MIN_AUTO_REFRESH_MS));
    }

    #[test]
    fn connecting_needs_both_an_address_and_a_token() {
        let mut state = AppState::default();
        assert!(state.begin_connect("", "t").is_none());
        assert!(state.begin_connect("http://x", "").is_none());
        let pair = state
            .begin_connect(" http://x ", "s3cret")
            .expect("credentials");
        assert_eq!(pair.0, "http://x");
        assert_eq!(state.connection(), Connection::Connecting);
    }

    #[test]
    fn disconnecting_clears_the_token_but_keeps_the_list() {
        let mut state = AppState::default();
        state.begin_connect("http://x", "s3cret");
        let issued = state.issue();
        state.apply_sessions(issued, rows(&[("a", "A")]));

        state.disconnected();
        assert_eq!(state.connection(), Connection::Disconnected);
        assert_eq!(state.masked_token(), "");
        assert_eq!(state.sessions().len(), 1);
    }

    /// The request number a caller sends back must be the one this state
    /// stamped, or every reply reads as stale and the rail stays empty.
    #[test]
    fn a_reply_numbered_by_issue_is_applied() {
        let mut state = AppState::default();
        state.begin_connect("http://x", "s3cret");
        state.connected();
        let issued = state.issue();
        state.begin_refresh();
        state.apply_sessions(issued, rows(&[("a", "A")]));
        assert_eq!(state.sessions().len(), 1, "the list is not dropped");
        assert_eq!(state.generation(), issued);
    }

    /// Disconnecting invalidates whatever was in flight, so the next screen
    /// cannot be overwritten by an answer for the socket that just closed.
    #[test]
    fn disconnecting_makes_in_flight_replies_stale() {
        let mut state = AppState::default();
        state.begin_connect("http://x", "s3cret");
        state.connected();
        let issued = state.issue();
        state.begin_refresh();
        state.disconnected();

        assert!(!state.is_current(issued), "the old socket is stale");
        state.apply_sessions(issued, rows(&[("a", "A")]));
        assert!(state.sessions().is_empty(), "a late list is ignored");
    }

    /// A token typed for one endpoint must never be handed to a
    /// different one: that would send a secret meant for an HTTPS host to
    /// whatever the user typed next, including loopback.
    #[test]
    fn a_token_is_never_reused_for_a_different_endpoint() {
        let mut state = AppState::default();
        state.begin_connect("https://host.example", "s3cret");
        state.failed("boom");

        // Same endpoint: the buffered credential is reusable.
        assert_eq!(
            state.reuse("https://host.example"),
            Some(("https://host.example".to_string(), "s3cret".to_string()))
        );

        // Any other endpoint, including the loopback default, gets nothing.
        let mut other = AppState::default();
        other.begin_connect("https://host.example", "s3cret");
        other.failed("boom");
        assert_eq!(other.reuse("http://127.0.0.1:7421"), None);
        assert_eq!(other.reuse("https://evil.example"), None);
    }

    /// A row without a `status` says "unknown"; a row with one says exactly
    /// what the daemon said — the badge must not invent "idle".
    #[test]
    fn a_row_reports_the_daemon_status_or_unknown() {
        let unset = SessionRow::new("s1", "one");
        assert_eq!(unset.state_label(), "unknown");
        assert!(!unset.is_running());

        let running = SessionRow::new("s2", "two").with_state(Some("running".to_string()), None);
        assert_eq!(running.state_label(), "running");
        assert!(running.is_running());

        let queued = SessionRow::new("s3", "three").with_state(Some("queued".to_string()), None);
        assert!(queued.is_running());
        assert_eq!(queued.state_label(), "queued");
    }

    /// `queued=true` says the prompt was parked behind the running turn; it
    /// must never claim to have started.
    #[test]
    fn a_queued_send_says_so_instead_of_sent() {
        let mut state = AppState::default();
        let issued = state.issue();
        state.apply_sessions(issued, rows(&[("a", "A")]));
        state.set_draft("hello");
        state.begin_send().expect("a send started");

        state.sent(crate::remote::SubmitOutcome {
            queued: true,
            status: Some("running".to_string()),
        });
        assert_eq!(state.status(), "queued behind the running turn");
        assert!(!state.sending());
    }

    /// Cancelling is one request: a second call while one is in flight returns
    /// `None`, so a double tap never send two.
    #[test]
    fn a_cancel_is_sent_once() {
        let mut state = AppState::default();
        let issued = state.issue();
        state.apply_sessions(
            issued,
            rows(&[("a", "A")])
                .into_iter()
                .map(|row| row.with_state(Some("running".to_string()), None))
                .collect(),
        );
        assert!(state.open_is_running());
        assert_eq!(state.begin_cancel().as_deref(), Some("a"));
        assert!(state.cancelling());
        assert_eq!(state.begin_cancel(), None, "a second cancel is refused");

        state.cancelled(true);
        assert!(!state.cancelling());
        assert_eq!(state.open_state_label(), "idle");
        assert!(!state.open_is_running());
    }

    /// A created thread is prepended and opened, so the user lands in it.
    #[test]
    fn a_created_thread_is_opened() {
        let mut state = AppState::default();
        let issued = state.issue();
        state.apply_sessions(issued, rows(&[("a", "A")]));
        assert!(state.begin_create());
        assert!(state.creating());

        state.created(
            SessionRow::new("new", "New thread").with_state(Some("idle".to_string()), None),
        );
        assert!(!state.creating());
        assert_eq!(state.selected().map(|row| row.id.as_str()), Some("new"));
        assert_eq!(state.sessions()[0].id, "new");
    }

    /// The model switch updates the row at once, without waiting for a poll.
    #[test]
    fn a_model_switch_updates_the_open_row() {
        let mut state = AppState::default();
        let issued = state.issue();
        state.apply_sessions(issued, rows(&[("a", "A")]));

        state.model_set(Some("gpt-5.1-codex".to_string()));
        assert_eq!(state.open_model(), Some("gpt-5.1-codex"));
        assert_eq!(state.status(), "model: gpt-5.1-codex");
    }
}
