package eix

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
)

// Notification is one daemon event delivered over SSE.
type Notification struct {
	Method string          `json:"method"`
	Params json.RawMessage `json:"params"`
}

// Decode unmarshals the notification payload into out.
func (n *Notification) Decode(out any) error {
	return json.Unmarshal(n.Params, out)
}

// Events opens the SSE stream. With one or more session ids the stream carries
// those sessions plus global notifications; with none it carries everything.
// Close the stream when done.
func (c *Client) Events(ctx context.Context, sessionIDs ...string) (*EventStream, error) {
	query := url.Values{}
	for _, id := range sessionIDs {
		query.Add("session_id", id)
	}
	path := "/events"
	if encoded := query.Encode(); encoded != "" {
		path += "?" + encoded
	}
	resp, err := c.do(ctx, http.MethodGet, path, nil, true)
	if err != nil {
		return nil, err
	}
	if resp.StatusCode != http.StatusOK {
		return nil, decodeHTTPError(resp)
	}
	return &EventStream{response: resp, reader: bufio.NewReaderSize(resp.Body, 64*1024)}, nil
}

// EventStream is a forward-only SSE reader. next returns io.EOF when the
// daemon closes the stream.
type EventStream struct {
	response *http.Response
	reader   *bufio.Reader
	closed   bool
}

// Next returns the next notification. It skips heartbeat comments.
func (s *EventStream) Next() (*Notification, error) {
	if s.closed {
		return nil, io.EOF
	}
	var data []string
	for {
		line, err := s.reader.ReadString('\n')
		if err != nil && err != io.EOF {
			_ = s.Close()
			return nil, err
		}
		line = strings.TrimRight(line, "\r\n")
		if line == "" {
			if len(data) > 0 {
				notification, decodeErr := decodeNotification(data)
				data = data[:0]
				if decodeErr != nil {
					_ = s.Close()
					return nil, decodeErr
				}
				return notification, nil
			}
			if err == io.EOF {
				_ = s.Close()
				return nil, io.EOF
			}
			continue
		}
		if !strings.HasPrefix(line, ":") {
			field, value, _ := strings.Cut(line, ":")
			if field == "data" {
				data = append(data, strings.TrimPrefix(value, " "))
			}
		}
		if err == io.EOF {
			if len(data) > 0 {
				notification, decodeErr := decodeNotification(data)
				_ = s.Close()
				if decodeErr != nil {
					return nil, decodeErr
				}
				return notification, nil
			}
			_ = s.Close()
			return nil, io.EOF
		}
	}
}

// Close stops the stream. It is safe to call more than once.
func (s *EventStream) Close() error {
	if s.closed {
		return nil
	}
	s.closed = true
	return s.response.Body.Close()
}

func decodeNotification(data []string) (*Notification, error) {
	if len(data) == 0 {
		return nil, nil
	}
	var notification Notification
	if err := json.Unmarshal([]byte(strings.Join(data, "\n")), &notification); err != nil {
		return nil, fmt.Errorf("eix: decode event: %w", err)
	}
	return &notification, nil
}

// TurnStream is the event stream for one submitted prompt. It ends after the
// matching `turn.completed` notification.
type TurnStream struct {
	stream *EventStream
	turnID string
	done   bool
}

// PromptStream subscribes to the session before submitting, then streams
// notifications until the started turn completes. Close the stream when done.
func (c *Client) PromptStream(ctx context.Context, sessionID SessionID, text string, images []string) (*TurnStream, error) {
	stream, err := c.Events(ctx, sessionID)
	if err != nil {
		return nil, err
	}
	started, err := c.Prompt(ctx, sessionID, text, images)
	if err != nil {
		_ = stream.Close()
		return nil, err
	}
	return &TurnStream{stream: stream, turnID: started.TurnID}, nil
}

// Next returns the next notification for the turn, including its final
// `turn.completed`. It returns io.EOF afterwards.
func (t *TurnStream) Next() (*Notification, error) {
	if t.done {
		return nil, io.EOF
	}
	for {
		notification, err := t.stream.Next()
		if err != nil {
			return nil, err
		}
		if notification.Method == "turn.completed" {
			var completed struct {
				TurnID string `json:"turn_id"`
			}
			if json.Unmarshal(notification.Params, &completed) == nil && completed.TurnID == t.turnID {
				t.done = true
				return notification, nil
			}
		}
		return notification, nil
	}
}

// Close stops the underlying event stream.
func (t *TurnStream) Close() error {
	return t.stream.Close()
}
