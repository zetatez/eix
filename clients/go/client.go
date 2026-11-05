// Package eix is a dependency-free Go client for the eix daemon HTTP API.
//
// The daemon must expose HTTP (`[server] http` / `EIX_HTTP`) and a bearer
// token. Create a client with New and call the typed helpers:
//
//	client := eix.New("http://127.0.0.1:7778", token)
//	session, err := client.CreateSession(ctx, eix.CreateSessionParams{Name: "task"})
//	if err != nil { ... }
//	_, err = client.SetInterrupt(ctx, session.ID, eix.InterruptNever)
//
// Every helper is a thin wrapper over POST /rpc; RPC escapes to any method the
// daemon exposes.
package eix

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strings"
	"sync/atomic"
)

// Error is an HTTP or JSON-RPC failure returned by the daemon.
type Error struct {
	Status  int
	Code    string
	Message string
}

func (e *Error) Error() string {
	switch {
	case e.Code != "" && e.Message != "":
		return fmt.Sprintf("eix: %s (%s, HTTP %d)", e.Message, e.Code, e.Status)
	case e.Message != "":
		return fmt.Sprintf("eix: %s (HTTP %d)", e.Message, e.Status)
	case e.Code != "":
		return fmt.Sprintf("eix: %s (HTTP %d)", e.Code, e.Status)
	default:
		return fmt.Sprintf("eix: HTTP %d", e.Status)
	}
}

// IsUnauthorized reports whether err is an authentication failure.
func IsUnauthorized(err error) bool {
	var e *Error
	return errors.As(err, &e) && e.Status == http.StatusUnauthorized
}

// Client is an HTTP JSON-RPC client. It is safe for concurrent use.
type Client struct {
	BaseURL string
	Token   string
	HTTP    *http.Client
	Headers http.Header

	nextID *atomic.Uint64
}

// New creates a client for baseURL. A trailing slash is ignored.
func New(baseURL, token string) *Client {
	return &Client{
		BaseURL: strings.TrimRight(baseURL, "/"),
		Token:   token,
		HTTP:    http.DefaultClient,
		Headers: make(http.Header),
		nextID:  new(atomic.Uint64),
	}
}

// WithToken returns a copy of the client using a different token. The copy
// shares the HTTP client but has its own request counter.
func (c *Client) WithToken(token string) *Client {
	clone := New(c.BaseURL, token)
	clone.HTTP = c.HTTP
	clone.Headers = c.Headers.Clone()
	return clone
}

type rpcRequest struct {
	JSONRPC string `json:"jsonrpc"`
	ID      uint64 `json:"id"`
	Method  string `json:"method"`
	Params  any    `json:"params"`
}

type rpcResponse struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      uint64          `json:"id"`
	Result  json.RawMessage `json:"result"`
	Error   *struct {
		Code    string `json:"code"`
		Message string `json:"message"`
	} `json:"error"`
}

// RPC sends one JSON-RPC request and decodes its result into out. Pass nil for
// result to discard it.
func (c *Client) RPC(ctx context.Context, method string, params, out any) error {
	if params == nil {
		params = map[string]any{}
	}
	id := c.nextID.Add(1)
	payload, err := json.Marshal(rpcRequest{
		JSONRPC: "2.0",
		ID:      id,
		Method:  method,
		Params:  params,
	})
	if err != nil {
		return fmt.Errorf("eix: encode %s: %w", method, err)
	}
	resp, err := c.do(ctx, http.MethodPost, "/rpc", payload, true)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return decodeHTTPError(resp)
	}
	var envelope rpcResponse
	if err := json.NewDecoder(resp.Body).Decode(&envelope); err != nil {
		return fmt.Errorf("eix: decode %s response: %w", method, err)
	}
	if envelope.ID != id {
		return &Error{
			Status:  http.StatusOK,
			Code:    "bad_response",
			Message: fmt.Sprintf("response id %d does not match request %d", envelope.ID, id),
		}
	}
	if envelope.Error != nil {
		return &Error{
			Status:  http.StatusOK,
			Code:    envelope.Error.Code,
			Message: envelope.Error.Message,
		}
	}
	if out == nil || len(envelope.Result) == 0 || bytes.Equal(envelope.Result, []byte("null")) {
		return nil
	}
	if err := json.Unmarshal(envelope.Result, out); err != nil {
		return fmt.Errorf("eix: decode %s result: %w", method, err)
	}
	return nil
}

// Health probes the daemon without authentication.
func (c *Client) Health(ctx context.Context) (*Health, error) {
	var out Health
	if err := c.getJSON(ctx, "/health", false, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

// OpenAPI returns the daemon's OpenAPI document without authentication.
func (c *Client) OpenAPI(ctx context.Context) (json.RawMessage, error) {
	var out json.RawMessage
	if err := c.getJSON(ctx, "/openapi.json", false, &out); err != nil {
		return nil, err
	}
	return out, nil
}

// Stats returns aggregate daemon statistics.
func (c *Client) Stats(ctx context.Context) (*Stats, error) {
	var out Stats
	if err := c.getJSON(ctx, "/stats", true, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

// Pair redeems a one-time pairing code for a durable token. The request is
// deliberately unauthenticated; the code is the credential.
func (c *Client) Pair(ctx context.Context, code, name string) (*PairResult, error) {
	body := map[string]string{"code": code}
	if name != "" {
		body["name"] = name
	}
	payload, err := json.Marshal(body)
	if err != nil {
		return nil, err
	}
	resp, err := c.do(ctx, http.MethodPost, "/pair", payload, false)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, decodeHTTPError(resp)
	}
	var out PairResult
	if err := json.NewDecoder(resp.Body).Decode(&out); err != nil {
		return nil, fmt.Errorf("eix: decode pairing response: %w", err)
	}
	if out.Token == "" {
		return nil, &Error{Status: resp.StatusCode, Code: "bad_response", Message: "malformed pairing response"}
	}
	return &out, nil
}

// Sessions lists sessions, excluding archived ones by default.
func (c *Client) Sessions(ctx context.Context, includeArchived bool) ([]Session, error) {
	var out SessionList
	err := c.RPC(ctx, "session.list", map[string]any{
		"include_archived": includeArchived,
	}, &out)
	return out.Sessions, err
}

// CreateSession creates a session.
func (c *Client) CreateSession(ctx context.Context, params CreateSessionParams) (*Session, error) {
	var out SessionResult
	if err := c.RPC(ctx, "session.create", params, &out); err != nil {
		return nil, err
	}
	return &out.Session, nil
}

// Session fetches one session.
func (c *Client) Session(ctx context.Context, sessionID SessionID) (*Session, error) {
	var out SessionResult
	if err := c.RPC(ctx, "session.get", map[string]any{
		"session_id": sessionID,
	}, &out); err != nil {
		return nil, err
	}
	return &out.Session, nil
}

// Attach replays a session. When tail is non-nil only the newest events are
// returned.
func (c *Client) Attach(ctx context.Context, sessionID SessionID, tail *int) (*AttachResult, error) {
	params := map[string]any{"session_id": sessionID}
	if tail != nil {
		params["tail"] = *tail
	}
	var out AttachResult
	if err := c.RPC(ctx, "session.attach", params, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

// Prompt starts a turn. Stream it with Events or PromptStream.
func (c *Client) Prompt(ctx context.Context, sessionID SessionID, text string, images []string) (*SubmitResult, error) {
	if images == nil {
		images = []string{}
	}
	var out SubmitResult
	if err := c.RPC(ctx, "prompt.submit", map[string]any{
		"session_id": sessionID,
		"text":       text,
		"images":     images,
	}, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

// Cancel cancels the current turn and drops queued prompts.
func (c *Client) Cancel(ctx context.Context, sessionID SessionID) (*CancelResult, error) {
	var out CancelResult
	if err := c.RPC(ctx, "prompt.cancel", map[string]any{
		"session_id": sessionID,
	}, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

// Wait blocks until the session settles, a deadline passes, or it needs a human
// (when opts.StopOnAttention is set).
func (c *Client) Wait(ctx context.Context, sessionID SessionID, opts WaitOptions) (*SessionWaitResult, error) {
	params := map[string]any{"session_id": sessionID}
	if opts.TurnID != "" {
		params["turn_id"] = opts.TurnID
	}
	if opts.TimeoutSecs != nil {
		params["timeout_secs"] = *opts.TimeoutSecs
	}
	if opts.StopOnAttention {
		params["stop_on_attention"] = true
	}
	var out SessionWaitResult
	if err := c.RPC(ctx, "session.wait", params, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

// SetMode changes the session's execution mode.
func (c *Client) SetMode(ctx context.Context, sessionID SessionID, mode SessionMode) (*Session, error) {
	return c.sessionCall(ctx, "session.mode", map[string]any{
		"session_id": sessionID,
		"mode":       mode,
	})
}

// SetInterrupt chooses when approval and question cards may interrupt the user.
// The policy is stored on the session, so every client sees the same value.
func (c *Client) SetInterrupt(ctx context.Context, sessionID SessionID, policy InterruptPolicy) (*Session, error) {
	return c.sessionCall(ctx, "session.interrupt", map[string]any{
		"session_id": sessionID,
		"policy":     policy,
	})
}

// SetAsk chooses whether the agent may stop and ask at all. `AskNever` raises
// no cards and hides the question tool, so an unattended turn decides and
// verifies on its own.
func (c *Client) SetAsk(ctx context.Context, sessionID SessionID, policy AskPolicy) (*Session, error) {
	return c.sessionCall(ctx, "session.ask", map[string]any{
		"session_id": sessionID,
		"policy":     policy,
	})
}

// Rename renames a session.
func (c *Client) Rename(ctx context.Context, sessionID SessionID, name string) (*Session, error) {
	return c.sessionCall(ctx, "session.rename", map[string]any{
		"session_id": sessionID,
		"name":       name,
	})
}

func (c *Client) sessionCall(ctx context.Context, method string, params any) (*Session, error) {
	var out SessionResult
	if err := c.RPC(ctx, method, params, &out); err != nil {
		return nil, err
	}
	return &out.Session, nil
}

// Approvals lists pending approvals, optionally for one session.
func (c *Client) Approvals(ctx context.Context, sessionID SessionID) ([]ApprovalInfo, error) {
	params := map[string]any{}
	if sessionID != "" {
		params["session_id"] = sessionID
	}
	var out ApprovalListResult
	if err := c.RPC(ctx, "approval.list", params, &out); err != nil {
		return nil, err
	}
	return out.Approvals, nil
}

// Approve approves one blocking call or staged write.
func (c *Client) Approve(ctx context.Context, sessionID SessionID, approvalID string, choice ApprovalChoice) (*ApprovalResult, error) {
	choice.Decision = DecisionApprove
	return c.RespondApproval(ctx, sessionID, approvalID, choice)
}

// Always approves and remembers a matching rule for the chosen scope.
func (c *Client) Always(ctx context.Context, sessionID SessionID, approvalID string, scope ApprovalScope, choice ApprovalChoice) (*ApprovalResult, error) {
	choice.Decision = DecisionAlways
	choice.Scope = scope
	return c.RespondApproval(ctx, sessionID, approvalID, choice)
}

// Deny denies one call, optionally with a reason.
func (c *Client) Deny(ctx context.Context, sessionID SessionID, approvalID, reason string) (*ApprovalResult, error) {
	return c.RespondApproval(ctx, sessionID, approvalID, ApprovalChoice{
		Decision: DecisionDeny,
		Reason:   reason,
	})
}

// RespondApproval answers an approval card.
func (c *Client) RespondApproval(ctx context.Context, sessionID SessionID, approvalID string, choice ApprovalChoice) (*ApprovalResult, error) {
	params := map[string]any{
		"session_id":  sessionID,
		"approval_id": approvalID,
		"decision":    choice.Decision,
	}
	if choice.Scope != "" {
		params["scope"] = choice.Scope
	}
	if choice.Reason != "" {
		params["reason"] = choice.Reason
	}
	if len(choice.Hunks) > 0 {
		params["hunks"] = choice.Hunks
	}
	var out ApprovalResult
	if err := c.RPC(ctx, "approval.respond", params, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

// Answer selects a zero-based option of the next single question.
func (c *Client) Answer(ctx context.Context, sessionID SessionID, inputID string, optionIndex int) (*InputResult, error) {
	return c.RespondInput(ctx, InputRespondParams{
		SessionID:   sessionID,
		InputID:     inputID,
		OptionIndex: &optionIndex,
	})
}

// RespondInput answers one or more model questions.
func (c *Client) RespondInput(ctx context.Context, params InputRespondParams) (*InputResult, error) {
	var out InputResult
	if err := c.RPC(ctx, "input.respond", params, &out); err != nil {
		return nil, err
	}
	return &out, nil
}

func (c *Client) getJSON(ctx context.Context, path string, authenticated bool, out any) error {
	resp, err := c.do(ctx, http.MethodGet, path, nil, authenticated)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return decodeHTTPError(resp)
	}
	if err := json.NewDecoder(resp.Body).Decode(out); err != nil {
		return fmt.Errorf("eix: decode %s: %w", path, err)
	}
	return nil
}

func (c *Client) do(ctx context.Context, method, path string, body []byte, authenticated bool) (*http.Response, error) {
	var reader io.Reader
	if body != nil {
		reader = bytes.NewReader(body)
	}
	req, err := http.NewRequestWithContext(ctx, method, c.BaseURL+path, reader)
	if err != nil {
		return nil, err
	}
	for key, values := range c.Headers {
		for _, value := range values {
			req.Header.Add(key, value)
		}
	}
	if body != nil {
		req.Header.Set("content-type", "application/json")
		req.Header.Set("accept", "application/json")
	}
	if authenticated && c.Token != "" {
		req.Header.Set("authorization", "Bearer "+c.Token)
	}
	resp, err := c.HTTP.Do(req)
	if err != nil {
		return nil, err
	}
	return resp, nil
}

func decodeHTTPError(resp *http.Response) error {
	defer resp.Body.Close()
	body, _ := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	e := &Error{
		Status:  resp.StatusCode,
		Message: fmt.Sprintf("HTTP %d", resp.StatusCode),
	}
	if resp.StatusCode == http.StatusUnauthorized {
		e.Code = "unauthorized"
		e.Message = "unauthorized: check the daemon token"
		return e
	}
	var payload struct {
		Error   json.RawMessage `json:"error"`
		Code    string          `json:"code"`
		Message string          `json:"message"`
		Detail  string          `json:"detail"`
		Title   string          `json:"title"`
	}
	if err := json.Unmarshal(body, &payload); err == nil {
		if payload.Code != "" {
			e.Code = payload.Code
		}
		switch {
		case payload.Message != "":
			e.Message = payload.Message
		case payload.Detail != "":
			e.Message = payload.Detail
		case payload.Title != "":
			e.Message = payload.Title
		}
		if len(payload.Error) > 0 {
			var text string
			if json.Unmarshal(payload.Error, &text) == nil {
				if e.Code == "" {
					e.Code = "http_error"
				}
				e.Message = text
			} else {
				var rpc struct {
					Code    string `json:"code"`
					Message string `json:"message"`
				}
				if json.Unmarshal(payload.Error, &rpc) == nil {
					if rpc.Code != "" {
						e.Code = rpc.Code
					}
					if rpc.Message != "" {
						e.Message = rpc.Message
					}
				}
			}
		}
	}
	return e
}
