package eix

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestSetInterruptSendsPolicyAndDecodesSession(t *testing.T) {
	var method string
	var params map[string]any
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/rpc" {
			t.Errorf("path = %q, want /rpc", r.URL.Path)
		}
		if got := r.Header.Get("Authorization"); got != "Bearer secret" {
			t.Errorf("authorization = %q", got)
		}
		var body struct {
			ID     uint64          `json:"id"`
			Method string          `json:"method"`
			Params json.RawMessage `json:"params"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Fatalf("decode request: %v", err)
		}
		method = body.Method
		if err := json.Unmarshal(body.Params, &params); err != nil {
			t.Fatalf("decode params: %v", err)
		}
		w.Header().Set("content-type", "application/json")
		fmt.Fprintf(w, `{"jsonrpc":"2.0","id":%d,"result":{"session":{`+
			`"id":"s1","name":"n","cwd":"/tmp","status":"idle","origin":"user",`+
			`"mode":"build","interrupt":"never","ask":"always","archived":false,`+
			`"created_at":0,"updated_at":0}}}`, body.ID)
	}))
	defer server.Close()

	client := New(server.URL, "secret")
	session, err := client.SetInterrupt(context.Background(), "s1", InterruptNever)
	if err != nil {
		t.Fatalf("SetInterrupt: %v", err)
	}
	if method != "session.interrupt" {
		t.Errorf("method = %q", method)
	}
	if params["session_id"] != "s1" || params["policy"] != "never" {
		t.Errorf("params = %#v", params)
	}
	if session.Interrupt != InterruptNever {
		t.Errorf("interrupt = %q", session.Interrupt)
	}
}

func TestSetAskSendsPolicy(t *testing.T) {
	var params map[string]any
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var body struct {
			ID     uint64          `json:"id"`
			Params json.RawMessage `json:"params"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Fatalf("decode request: %v", err)
		}
		if err := json.Unmarshal(body.Params, &params); err != nil {
			t.Fatalf("decode params: %v", err)
		}
		w.Header().Set("content-type", "application/json")
		fmt.Fprintf(w, `{"jsonrpc":"2.0","id":%d,"result":{"session":{`+
			`"id":"s1","name":"n","cwd":"/tmp","status":"idle","origin":"user",`+
			`"mode":"build","interrupt":"focused","ask":"risky","archived":false,`+
			`"created_at":0,"updated_at":0}}}`, body.ID)
	}))
	defer server.Close()

	client := New(server.URL, "secret")
	session, err := client.SetAsk(context.Background(), "s1", AskRisky)
	if err != nil {
		t.Fatalf("SetAsk: %v", err)
	}
	if params["policy"] != "risky" {
		t.Errorf("params = %#v", params)
	}
	if session.Ask != AskRisky {
		t.Errorf("ask = %q", session.Ask)
	}
}

func TestRPCErrorCarriesCodeAndMessage(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var body struct {
			ID uint64 `json:"id"`
		}
		_ = json.NewDecoder(r.Body).Decode(&body)
		w.Header().Set("content-type", "application/json")
		fmt.Fprintf(w, `{"jsonrpc":"2.0","id":%d,"error":{"code":"not_found","message":"no such session"}}`, body.ID)
	}))
	defer server.Close()

	client := New(server.URL, "secret")
	_, err := client.SetInterrupt(context.Background(), "missing", InterruptNever)
	var e *Error
	if !errors.As(err, &e) {
		t.Fatalf("err = %v, want *Error", err)
	}
	if e.Code != "not_found" || e.Message != "no such session" {
		t.Errorf("error = %#v", e)
	}
}

func TestUnauthorizedIsRecognizable(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusUnauthorized)
	}))
	defer server.Close()

	client := New(server.URL, "wrong")
	_, err := client.Stats(context.Background())
	if !IsUnauthorized(err) {
		t.Fatalf("err = %v, want unauthorized", err)
	}
}

func TestPairDoesNotRequireAuth(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/pair" {
			t.Errorf("path = %q", r.URL.Path)
		}
		if got := r.Header.Get("Authorization"); got != "" {
			t.Errorf("pairing must not send a token, got %q", got)
		}
		var body map[string]string
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Fatalf("decode body: %v", err)
		}
		if body["code"] != "1a2b" || body["name"] != "laptop" {
			t.Errorf("body = %#v", body)
		}
		w.Header().Set("content-type", "application/json")
		io.WriteString(w, `{"token":"new-token","client":{"id":"c1","name":"laptop","created_at":1,"revoked":false}}`)
	}))
	defer server.Close()

	client := New(server.URL, "")
	result, err := client.Pair(context.Background(), "1a2b", "laptop")
	if err != nil {
		t.Fatalf("Pair: %v", err)
	}
	if result.Token != "new-token" || result.Client.Name != "laptop" {
		t.Errorf("result = %#v", result)
	}
}

func TestEventsParsesSplitFrames(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		ids := r.URL.Query()["session_id"]
		if strings.Join(ids, ",") != "s1,s2" {
			t.Errorf("session_id = %#v", ids)
		}
		w.Header().Set("content-type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		flusher := w.(http.Flusher)
		fmt.Fprint(w, ": connected\n\n")
		fmt.Fprint(w, "data: {\"method\":\"message.delta\",\"params\":{\"delta\":\"he")
		flusher.Flush()
		fmt.Fprint(w, "llo\"}}\n\n")
		fmt.Fprint(w, "data: {\"method\":\"turn.completed\",\"params\":{\"turn_id\":\"t1\"}}\n\n")
		flusher.Flush()
	}))
	defer server.Close()

	client := New(server.URL, "secret")
	stream, err := client.Events(context.Background(), "s1", "s2")
	if err != nil {
		t.Fatalf("Events: %v", err)
	}
	defer stream.Close()

	first, err := stream.Next()
	if err != nil {
		t.Fatalf("first event: %v", err)
	}
	if first.Method != "message.delta" {
		t.Errorf("method = %q", first.Method)
	}
	var delta struct {
		Delta string `json:"delta"`
	}
	if err := first.Decode(&delta); err != nil || delta.Delta != "hello" {
		t.Errorf("delta = %#v, err = %v", delta, err)
	}

	second, err := stream.Next()
	if err != nil {
		t.Fatalf("second event: %v", err)
	}
	if second.Method != "turn.completed" {
		t.Errorf("method = %q", second.Method)
	}
	if _, err := stream.Next(); !errors.Is(err, io.EOF) {
		t.Errorf("tail err = %v, want EOF", err)
	}
}

func TestStatsAndHealth(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/health":
			io.WriteString(w, `{"ok":true,"version":"1.2.3"}`)
		case "/stats":
			if r.Header.Get("Authorization") != "Bearer secret" {
				t.Errorf("stats must authenticate")
			}
			io.WriteString(w, `{"version":"1.2.3","sessions":2,"default_model":"m"}`)
		default:
			t.Errorf("unexpected path %q", r.URL.Path)
		}
	}))
	defer server.Close()

	client := New(server.URL, "secret")
	health, err := client.Health(context.Background())
	if err != nil || !health.OK || health.Version != "1.2.3" {
		t.Fatalf("health = %#v, err = %v", health, err)
	}
	stats, err := client.Stats(context.Background())
	if err != nil || stats.Sessions != 2 || stats.DefaultModel != "m" {
		t.Fatalf("stats = %#v, err = %v", stats, err)
	}
}

func TestErrorFormatting(t *testing.T) {
	e := &Error{Status: 404, Code: "not_found", Message: "missing"}
	if got := e.Error(); !strings.Contains(got, "missing") || !strings.Contains(got, "not_found") {
		t.Errorf("Error() = %q", got)
	}
}
