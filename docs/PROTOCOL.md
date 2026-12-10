# `vmax serve` protocol (version 1)

`vmax serve` is the app server that editor extensions, desktop and web front-ends use. It speaks
JSON-RPC 2.0.

| Transport | How |
|---|---|
| stdio | `vmax serve --stdio`: one JSON message per line on stdin / stdout. Logs go to stderr. Used by the VS Code extension. |
| WebSocket | `vmax serve [--port N]` listens on `127.0.0.1` only. The URL and a random token are written to `~/.vmax/serve.json` (mode 0600). Connect with `ws://127.0.0.1:PORT/?token=TOKEN`, or send the subprotocol `vmax.TOKEN`. Requests with an `Origin` header are refused unless that origin was allowed with `--allow-origin` (this stops web pages from driving your agent). |

The server never prompts on a terminal. Anything that needs a person (tool approvals, plan
review, confirmations) is sent to the client as a notification with a `requestId`, and the client
answers with the matching `…/respond` request.

## Requests (client → server)

| Method | Params | Result |
|---|---|---|
| `initialize` | `{clientInfo?}` | `{protocolVersion, serverInfo, capabilities}` |
| `session/create` | `{cwd, model?, permissionMode?, resume?, continue?, worktree?, trustProject?}` | `{sessionId, model, permissionMode, sandbox, cwd, resumedMessages, warnings, projectSettingsUntrusted}` |
| `session/list` | `{cwd}` | `{sessions: [{sessionId, modified, preview}]}` |
| `session/send` | `{sessionId, text, agent?}` | `{accepted}`. `text` is anything you could type: a message, `/command`, `# memory note`, `@file` mentions. With `agent`, it goes to that teammate. |
| `session/interrupt` | `{sessionId, agent?}` | `{interrupted}` |
| `session/setMode` | `{sessionId, mode}` | `default`, `accept-edits`, `plan` or `bypass` |
| `session/setReasoning` | `{sessionId, effort?, thinking?, show?}` | `effort`: `none`…`max` or `default`; `thinking`: `auto`, `on` or `off`; `show`: whether thinking text is returned. Returns `{effort, thinking, show, label}`. Fails while the agent is busy. |
| `session/status` | `{sessionId}` | `{costUsd, costIsLowerBound, usage, contextFraction, permissionMode, reasoning, focus, agents[], cwd}` |
| `session/history` | `{sessionId}` | `{messages: [{role, content: [text / tool_use / tool_result / image]}]}` |
| `session/close` | `{sessionId}` | `{closed, worktree}` |
| `approval/respond` | `{requestId, decision: "once" \| "always" \| "deny", feedback?}` | `{ok}` |
| `plan/respond` | `{requestId, mode: "accept-edits" \| "default" \| null}` | `{ok}`. `null` means keep planning. |
| `confirm/respond` | `{requestId, yes}` | `{ok}` |
| `shutdown` | | Closes every session and ends the connection. |

`projectSettingsUntrusted: true` means the project's `.vmax/settings.json` (hooks, MCP servers,
allow rules, checks) is being ignored. Show the user, and re-create the session with
`trustProject: true` if they agree.

## Notifications (server → client)

| Method | Params |
|---|---|
| `session/event` | `{sessionId, event}`: every agent event, as in `--output-format stream-json`. Types include `text_delta`, `stream_reset`, `thinking_delta`, `thinking`, `assistant_text`, `tool_start`, `tool_end`, `permission_denied`, `usage`, `team_message`, `agent_status`, `task_updated`, `compacted`, `notice` and `done`. |
| `session/output` | `{sessionId, text, ansi}`: output of slash commands. `text` is plain; `ansi` keeps the colours. |
| `session/focus` | `{sessionId, agent}`: `/agent` switched who the user is talking to |
| `approval/request` | `{sessionId, requestId, agent, tool, summary, reason, rule, preview}`. `preview` is a unified diff for edits, when there is one. |
| `plan/request` | `{sessionId, requestId, plan}` |
| `confirm/request` | `{sessionId, requestId, question}` |
| `session/exitRequested` | `{sessionId}`: the user typed `/exit` |

## Example

```json
→ {"jsonrpc":"2.0","id":1,"method":"session/create","params":{"cwd":"/work/app"}}
← {"jsonrpc":"2.0","id":1,"result":{"sessionId":"7af3…","model":"anthropic/claude-sonnet-5-5",…}}
→ {"jsonrpc":"2.0","id":2,"method":"session/send","params":{"sessionId":"7af3…","text":"fix the failing test"}}
← {"jsonrpc":"2.0","method":"session/event","params":{"sessionId":"7af3…","event":{"type":"text_delta","agent":"main","text":"Let me"}}}
← {"jsonrpc":"2.0","method":"approval/request","params":{"requestId":"r12…","tool":"Edit","preview":"@@ …"}}
→ {"jsonrpc":"2.0","id":3,"method":"approval/respond","params":{"requestId":"r12…","decision":"once"}}
```

## Through V-max Server

[V-max Server](server.md) relays this protocol from the browser to each person's sandboxed
`vmax serve` over a WebSocket at `/ws` (signed-in cookie, same-site Origin). Differences:

* `session/create`, `session/list` and `commands/list` take `project` (a folder name inside the
  person's workspace, or empty for the workspace itself) instead of `cwd`; the server sets `cwd`.
  `permissionMode` and `model` must be allowed by the admin. `session/create` results carry
  `project`.
* Refused: `auth/login` (keys are managed by the server), `shutdown`, and modes or models the
  admin hasn't allowed.
* Several tabs can share one person's sandbox. Notifications go to every tab, and an answer from
  any tab settles an approval.

Extra notifications from the server:

| Method | Params |
|---|---|
| `server/hello` | `{sessions: [{sessionId, project}]}`: sessions already running, sent first. Open approval, plan and confirm requests follow, so a new tab can answer them |
| `server/sessionStarted` | `{sessionId, project}`: another tab started a session |
| `server/answered` | `{requestId, answer}`: a tab answered a request |
| `server/runnerStopped` | `{reason}`: the sandbox stopped (idle, stopped by an admin, or an error) |
| `server/error` | `{message}`: the sandbox could not start |
