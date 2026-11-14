package eix

import "encoding/json"

// SessionID identifies one daemon session.
type SessionID = string

// SessionMode is the session's capability ceiling.
type SessionMode string

const (
	ModeChat  SessionMode = "chat"
	ModePlan  SessionMode = "plan"
	ModeBuild SessionMode = "build"
	ModeAuto  SessionMode = "auto"
	ModeFull  SessionMode = "full"
)

// InterruptPolicy controls when approval and question cards may pull the user
// away from their work. It never changes whether the daemon asks.
type InterruptPolicy string

const (
	InterruptAlways  InterruptPolicy = "always"
	InterruptFocused InterruptPolicy = "focused"
	InterruptNever   InterruptPolicy = "never"
)

// SessionStatus is the daemon-side turn state.
type SessionStatus string

const (
	StatusIdle             SessionStatus = "idle"
	StatusRunning          SessionStatus = "running"
	StatusAwaitingApproval SessionStatus = "awaiting_approval"
	StatusAwaitingInput    SessionStatus = "awaiting_input"
	StatusError            SessionStatus = "error"
	StatusPaused           SessionStatus = "paused"
)

// SessionOrigin records how a session came to exist.
type SessionOrigin string

const (
	OriginUser  SessionOrigin = "user"
	OriginFork  SessionOrigin = "fork"
	OriginAgent SessionOrigin = "agent"
)

// ProjectRole says how a session relates to its project.
type ProjectRole string

const (
	RoleWorker      ProjectRole = "worker"
	RoleCoordinator ProjectRole = "coordinator"
)

// NameSource records where a session's current name came from. A manual name
// is never overwritten by the periodic auto-rename.
type NameSource string

const (
	NameInitial NameSource = "initial"
	NameAuto    NameSource = "auto"
	NameManual  NameSource = "manual"
)

// ApprovalDecision answers a pending approval card.
type ApprovalDecision string

const (
	DecisionApprove ApprovalDecision = "approve"
	DecisionDeny    ApprovalDecision = "deny"
	DecisionAlways  ApprovalDecision = "always"
)

// ApprovalScope says where an `always` decision is remembered.
type ApprovalScope string

const (
	ScopeOnce    ApprovalScope = "once"
	ScopeSession ApprovalScope = "session"
	ScopeProject ApprovalScope = "project"
	ScopeUser    ApprovalScope = "user"
)

// Session is one daemon session, as returned by `session.get`/`session.list`.
type Session struct {
	ID            SessionID       `json:"id"`
	Name          string          `json:"name"`
	Cwd           string          `json:"cwd"`
	Status        SessionStatus   `json:"status"`
	Model         *string         `json:"model"`
	PlanModel     *string         `json:"plan_model"`
	ParentID      *string         `json:"parent_id"`
	ForkedFromSeq *uint64         `json:"forked_from_seq"`
	Worktree      *string         `json:"worktree"`
	Origin        SessionOrigin   `json:"origin"`
	Mode          SessionMode     `json:"mode"`
	Interrupt     InterruptPolicy `json:"interrupt"`
	Agent         *string         `json:"agent"`
	Archived      bool            `json:"archived"`
	ProjectID     *string         `json:"project_id"`
	Role          ProjectRole     `json:"role"`
	NameSource    NameSource      `json:"name_source"`
	AutoNameTurns int64           `json:"auto_name_turns"`
	CreatedAt     int64           `json:"created_at"`
	UpdatedAt     int64           `json:"updated_at"`
}

// Health is the unauthenticated liveness response.
type Health struct {
	OK      bool   `json:"ok"`
	Version string `json:"version"`
}

// Stats is the compact daemon snapshot served by `GET /stats`.
type Stats struct {
	Version          string `json:"version"`
	UptimeSecs       uint64 `json:"uptime_secs"`
	Sessions         int    `json:"sessions"`
	ArchivedSessions int    `json:"archived_sessions"`
	RunningSessions  int    `json:"running_sessions"`
	Events           int    `json:"events"`
	DBBytes          uint64 `json:"db_bytes"`
	BlobCount        int    `json:"blob_count"`
	BlobBytes        uint64 `json:"blob_bytes"`
	Skills           int    `json:"skills"`
	MCPServers       int    `json:"mcp_servers"`
	DefaultModel     string `json:"default_model"`
}

// ClientToken is a durable credential minted by pairing. It never contains the
// token itself.
type ClientToken struct {
	ID         string `json:"id"`
	Name       string `json:"name"`
	CreatedAt  int64  `json:"created_at"`
	LastUsedAt *int64 `json:"last_used_at"`
	Revoked    bool   `json:"revoked"`
}

// PairResult is returned when a one-time code is redeemed for a token.
type PairResult struct {
	Token  string      `json:"token"`
	Client ClientToken `json:"client"`
}

// CreateSessionParams creates a session. Empty fields use daemon defaults.
type CreateSessionParams struct {
	Name     string      `json:"name,omitempty"`
	Cwd      string      `json:"cwd,omitempty"`
	Model    string      `json:"model,omitempty"`
	Worktree *bool       `json:"worktree,omitempty"`
	Mode     SessionMode `json:"mode,omitempty"`
	Agent    string      `json:"agent,omitempty"`
}

// SessionResult wraps the session returned by session-mutating calls.
type SessionResult struct {
	Session Session `json:"session"`
}

// SessionList is the result of `session.list`.
type SessionList struct {
	Sessions []Session `json:"sessions"`
}

// Goal is a session goal that persists across turns.
type Goal struct {
	Text      string `json:"text"`
	Done      bool   `json:"done"`
	CreatedAt int64  `json:"created_at"`
	UpdatedAt int64  `json:"updated_at"`
}

// AttachResult replays a session's visible history.
type AttachResult struct {
	Session Session  `json:"session"`
	Events  []Event  `json:"events"`
	HasMore bool     `json:"has_more"`
	Queued  []string `json:"queued"`
	Goal    *Goal    `json:"goal,omitempty"`
}

// Event is one persisted session event.
type Event struct {
	SessionID string          `json:"session_id"`
	Seq       uint64          `json:"seq"`
	TS        int64           `json:"ts"`
	Kind      string          `json:"kind"`
	Payload   json.RawMessage `json:"payload"`
}

// SubmitResult starts or queues one prompt.
type SubmitResult struct {
	Session Session `json:"session"`
	TurnID  string  `json:"turn_id"`
	Queued  bool    `json:"queued"`
}

// CancelResult reports whether a turn was cancelled.
type CancelResult struct {
	Cancelled bool `json:"cancelled"`
}

// WaitOptions narrows `session.wait`.
type WaitOptions struct {
	// Finish when this turn's `turn.completed` arrives.
	TurnID string
	// Give up after this many seconds and report TimedOut.
	TimeoutSecs *uint64
	// Return as soon as the session needs a human instead of blocking.
	StopOnAttention bool
}

// SessionWaitResult is returned by `session.wait`.
type SessionWaitResult struct {
	Session  Session         `json:"session"`
	TimedOut bool            `json:"timed_out"`
	Turn     json.RawMessage `json:"turn,omitempty"`
}

// ApprovalInfo is one pending approval card.
type ApprovalInfo struct {
	SessionID   string  `json:"session_id"`
	SessionName string  `json:"session_name"`
	ApprovalID  string  `json:"approval_id"`
	Kind        string  `json:"kind"`
	Tool        string  `json:"tool"`
	Summary     string  `json:"summary"`
	AgentName   *string `json:"agent_name,omitempty"`
	CreatedMS   int64   `json:"created_ms"`
}

// ApprovalListResult is the result of `approval.list`.
type ApprovalListResult struct {
	Approvals []ApprovalInfo `json:"approvals"`
}

// ApprovalResult reports whether an approval answer was accepted.
type ApprovalResult struct {
	Accepted bool `json:"accepted"`
}

// ApprovalChoice is the body of an approval answer.
type ApprovalChoice struct {
	Decision ApprovalDecision
	// Scope is where an `always` decision is remembered. Empty leaves the
	// daemon default.
	Scope  ApprovalScope
	Reason string
	// Hunks selects patch hunks. Empty means the whole change.
	Hunks []int
}

// InputRespondParams answers one or more model questions.
type InputRespondParams struct {
	SessionID string              `json:"session_id"`
	InputID   string              `json:"input_id,omitempty"`
	Answers   map[string][]string `json:"answers,omitempty"`
	// OptionIndex is the legacy single-question shortcut.
	OptionIndex *int `json:"option_index,omitempty"`
}

// InputResult reports whether a question answer was accepted.
type InputResult struct {
	Accepted bool `json:"accepted"`
}
