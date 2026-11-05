# eix Go client

Dependency-free Go client for the eix daemon HTTP API. It speaks JSON-RPC 2.0
over `POST /rpc` and reads the `/events` SSE stream with the standard library.

The daemon must expose HTTP:

```toml
[server]
http = "127.0.0.1:7778"
token = "{env:EIX_TOKEN}"
```

```sh
cd clients/go
go test ./...
```

The module path is `github.com/zetatez/eix/clients/go`; depend on it with a
local `replace` while the package is unpublished.

## Quick start

```go
package main

import (
	"context"
	"fmt"
	"log"

	eix "github.com/zetatez/eix/clients/go"
)

func main() {
	ctx := context.Background()
	client := eix.New("http://127.0.0.1:7778", "your-token")

	health, err := client.Health(ctx)
	if err != nil {
		log.Fatal(err)
	}
	fmt.Println(health.Version)

	session, err := client.CreateSession(ctx, eix.CreateSessionParams{
		Name: "task",
		Cwd:  "/repo",
	})
	if err != nil {
		log.Fatal(err)
	}

	// Cards only pull focus in the pane the user is reading.
	if _, err := client.SetInterrupt(ctx, session.ID, eix.InterruptFocused); err != nil {
		log.Fatal(err)
	}
	// Let the agent work unattended: no cards, no question tool.
	if _, err := client.SetAsk(ctx, session.ID, eix.AskNever); err != nil {
		log.Fatal(err)
	}

	started, err := client.Prompt(ctx, session.ID, "fix the failing tests", nil)
	if err != nil {
		log.Fatal(err)
	}
	result, err := client.Wait(ctx, session.ID, eix.WaitOptions{TurnID: started.TurnID})
	if err != nil {
		log.Fatal(err)
	}
	fmt.Println(result.Session.Status)
}
```

## Pairing

A browser or another machine should not copy the daemon's static token. Mint a
one-time code locally and redeem it over HTTP:

```sh
eix pair --name laptop
# pairing code: 1a2b-3c4d-5e6f-7a8b
```

```go
anonymous := eix.New("http://127.0.0.1:7778", "")
paired, err := anonymous.Pair(ctx, "1a2b-3c4d-5e6f-7a8b", "laptop")
if err != nil {
	log.Fatal(err)
}
client := anonymous.WithToken(paired.Token)
```

```sh
eix pair list
eix pair revoke <id>
```

## Sessions and turns

| Method | Purpose |
| --- | --- |
| `Health(ctx)` | Liveness (no token) |
| `OpenAPI(ctx)` | OpenAPI document (no token) |
| `Stats(ctx)` | Aggregate statistics |
| `Pair(ctx, code, name)` | Redeem a one-time code |
| `Sessions(ctx, includeArchived)` | Session list |
| `CreateSession(ctx, params)` | Create a session |
| `Session(ctx, id)` | One session |
| `Attach(ctx, id, tail)` | Replay persisted events |
| `Prompt(ctx, id, text, images)` | Start a turn |
| `Cancel(ctx, id)` | Cancel the current turn |
| `Wait(ctx, id, opts)` | Block until the session settles |
| `SetMode(ctx, id, mode)` | Change the execution mode |
| `SetInterrupt(ctx, id, policy)` | `always` / `focused` / `never` |
| `SetAsk(ctx, id, policy)` | `always` / `risky` / `never` |
| `Rename(ctx, id, name)` | Rename a session |
| `Approvals(ctx, sessionID)` | Pending approvals |
| `Approve` / `Always` / `Deny` | Answer an approval |
| `Answer` / `RespondInput` | Answer a model question |
| `Events(ctx, ids...)` | SSE notification stream |
| `PromptStream(ctx, id, text, images)` | Events for one prompt |

`SetInterrupt` is stored on the session, so every attached client sees the same
value. It only controls whether an existing card may pull focus; `SetAsk`
controls whether the agent may stop and ask at all.

`RPC(ctx, method, params, out)` reaches any daemon method, including ones added
after this package is released. `out` may be `nil` to discard the result.

## Events

```go
stream, err := client.Events(ctx, session.ID)
if err != nil {
	log.Fatal(err)
}
defer stream.Close()

for {
	notification, err := stream.Next()
	if errors.Is(err, io.EOF) {
		break
	}
	if err != nil {
		log.Fatal(err)
	}
	switch notification.Method {
	case "message.delta":
		var delta struct {
			Delta string `json:"delta"`
		}
		_ = notification.Decode(&delta)
		fmt.Print(delta.Delta)
	case "tool.approval_required":
		var approval struct {
			ApprovalID string `json:"approval_id"`
			Risk       string `json:"risk"`
		}
		_ = notification.Decode(&approval)
		_, _ = client.Approve(ctx, session.ID, approval.ApprovalID, eix.ApprovalChoice{})
	}
}
```

`PromptStream` subscribes before submitting, so early deltas are not lost, and
returns `io.EOF` after the matching `turn.completed`:

```go
turn, err := client.PromptStream(ctx, session.ID, "run the tests", nil)
if err != nil {
	log.Fatal(err)
}
defer turn.Close()
for {
	notification, err := turn.Next()
	if errors.Is(err, io.EOF) {
		break
	}
	if err != nil {
		log.Fatal(err)
	}
	_ = notification
}
```

## Errors

Failures are `*eix.Error`:

```go
var e *eix.Error
if errors.As(err, &e) {
	fmt.Println(e.Status, e.Code, e.Message)
}
if eix.IsUnauthorized(err) {
	// The token is missing, revoked or wrong.
}
```

HTTP failures carry the status; JSON-RPC failures carry the stable `code` and
`message` from the daemon.
