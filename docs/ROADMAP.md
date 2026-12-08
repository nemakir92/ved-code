# Vector Code — Capability Status & Roadmap

Legend: ✅ shipped in Phase 1 · 🟡 partly shipped / available through an extension point · ⏭ planned

| # | Capability | Status | Where / how |
|---|---|---|---|
| 1 | Multi-file codebase editing and refactoring | ✅ | `Read`/`Write`/`Edit`/`Glob`/`Grep`; read-before-write and stale-file protection; diffs in results |
| 2 | Autonomous shell, build and test execution | ✅ | `Bash` tool (sandboxed, timeouts, cancellation), allow-rules for unattended runs |
| 3 | Iterative error debugging and self-correction | ✅ | Errors returned to the model, nudge after 3 identical failures, max-token continuation, `Stop` hooks that keep going until checks pass |
| 4 | Read-only planning and automated code review | ✅ | `plan` mode + `ExitPlanMode` approval, `/review`, `/security-review`, reviewer subagents |
| 5 | Sandboxed execution and configurable permission modes | ✅ | 4 modes, allow/ask/deny rules, bubblewrap / Seatbelt sandbox, hard guards |
| 6 | Full Git workflow and pull request automation | ✅ | `/commit`, `/pr` (gh / glab), git safety prompt, push/force-push guards, CI review pipelines |
| 7 | Checkpoints, snapshots and session rewind | ✅ | Per-prompt file checkpoints, `/rewind`; git snapshots with `/snapshot` and `/restore` |
| 8 | Context compaction and persistent cross-session memory | ✅ | Auto and manual compaction; `Memory` tool, `#` notes, `memory.md` per project and per user; JSONL sessions with resume |
| 9 | Repo-level instruction files | ✅ | `VECTOR.md`, `AGENTS.md`, `CLAUDE.md`, nested directories, `VECTOR.local.md`, `/init` |
| 10 | Reusable skills, plugins and slash commands | ✅ | `SKILL.md` skills + `Skill` tool, `commands/*.md` with `$ARGUMENTS`, plugins bundling skills/commands/agents/hooks/MCP. ⏭ marketplace and install command |
| 11 | Deterministic lifecycle hooks and custom rules | ✅ | 7 hook events, exit-2 blocking, JSON decisions, permission rules |
| 12 | Isolated subagents and parallel orchestration | ✅ | `Task` subagents (parallel, bounded depth) **plus agent teams**: long-lived teammates, a shared task board with dependencies, inter-agent messaging, automatic lead wake-ups, `/agent` switching and `/team` |
| 13 | Git worktree isolation for parallel runs | ✅ | `Task` with `isolation: "worktree"`, `vector -w <name>`; auto-cleanup when nothing changed |
| 14 | Isolated cloud task delegation | ⏭ Phase 3 | See design below |
| 15 | Model Context Protocol integrations | ✅ | stdio + Streamable HTTP, paginated tool listing, image results. ⏭ OAuth, resources, prompts |
| 16 | Built-in browser, UI inspection, computer-use verification | 🟡 | Today: Playwright MCP server (`examples/settings.example.json`) + `Read` on screenshots. ⏭ Phase 2 native browser tool |
| 17 | Multimodal image input, asset generation, document creation | 🟡 | ✅ image input (`--image`, `@img.png`, `Read`). Asset and document generation via skills/MCP today. ⏭ native PDF reading, image-generation provider |
| 18 | Voice-driven coding and steering | ⏭ Phase 2 | See design below |
| 19 | Scheduled background automations and monitoring loops | 🟡 | `vector loop --every N`, CI `schedule:` examples. ⏭ `vector daemon` with a job store |
| 20 | Headless CI/CD integration | ✅ | `-p`, JSON / stream-JSON output, exit codes; GitHub Actions and GitLab CI examples |
| 21 | Cross-surface support (CLI, IDE, desktop, web, mobile) | 🟡 | CLI ✅. The core emits a surface-neutral `AgentEvent` stream and takes a pluggable `Approver`, which is the contract other surfaces build on. ⏭ `vector serve` |
| 22 | Cross-device session handoff and chat triggers | 🟡 | ✅ `@vector` mention trigger (GitHub Actions); sessions are portable JSONL. ⏭ handoff through `vector serve` + sync |
| 23 | Programmatic Agent SDKs | ✅ | Rust: `vector-core` (`vector_core::build` → `Agent::run`). Python: `vector_sdk` (`query`, `run`, `run_sync`). ⏭ TypeScript SDK |

## Phase 2: richer local agent
* **Streaming responses** (SSE for Anthropic and OpenAI) and extended thinking / reasoning-effort controls. Phase 1 receives each response whole and shows a spinner meanwhile.
* ~~Mid-run steering~~ — shipped with agent teams: the prompt stays live and messages are delivered at the agent's next step.
* **Voice:** push-to-talk in the REPL. Audio is captured with `cpal` and transcribed by local whisper.cpp (private by default) or a provider STT endpoint. Voice commands go into the same steering queue, and replies can be spoken through TTS.
* **Native browser tool:** a headless Chromium driven over CDP (`chromiumoxide`) with `navigate`, `click`, `type`, `screenshot`, DOM snapshot and console/network logs, so the agent can check UI changes against a local dev server. It sits under a separate `Browser` permission kind with a domain allow-list.
* **Computer use:** screenshots plus input events behind an explicit per-app approval.
* **`vector daemon`:** cron-like scheduled jobs and watch triggers (file changes, CI status, a webhook) that run headless sessions and send notifications to Slack, email or desktop.
* PDF/DOCX reading in `Read`, MCP OAuth, a native Windows sandbox (AppContainer / Job Objects), a cost table per model, and a plugin marketplace (`vector plugin install <git-url>` with pinned hashes).

## Phase 3: platform and surfaces
* **`vector serve`:** a JSON-RPC-over-WebSocket/stdio app server exposing `session.create/resume`, `turn.start/interrupt`, an event stream and approval requests. This is the single integration point for:
  * a VS Code / JetBrains extension (diff review, inline approvals),
  * a desktop app (Tauri) and a web UI,
  * mobile clients (connected to a desktop or cloud runner through a relay).
* **Cloud delegation:** `vector cloud run "task" --repo …` starts a disposable container (Firecracker / gVisor) holding a fresh clone, runs a headless session in bypass mode with egress allow-listing, and returns a branch or PR plus the transcript. It uses the same core and the same permission engine.
* **Session handoff:** sessions sync to the server, so you can start on desktop and continue on mobile or web (`vector -r <id>` anywhere). Chat triggers (`@vector` in Slack, Teams or GitHub) start cloud tasks.
* **Multi-agent orchestration:** ✅ agent teams shipped (v0.2). Next: an automatic merge step for teammate worktrees, team templates (e.g. `/team-preset fullstack`), and per-teammate model choice from the board.
* **TypeScript SDK** and an HTTP API.
