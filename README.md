# ▲ Vector Code

A secure, model-agnostic agentic coding harness, written in Rust. You bring the model (Anthropic, OpenAI, or any local or OpenAI-compatible server) and Vector Code supplies the agent loop, tools, permission system, sandbox, memory and extension points.

Phase 1 is a CLI agent. Its core is a library (`vector-core`) with a surface-neutral event stream, so IDE, desktop, web and mobile front-ends can use the same engine later.

```
vector                                   # interactive session
vector "fix the failing auth tests"      # interactive, starting with a prompt
vector -p "summarise this repo" --output-format json   # headless / CI
cat error.log | vector -p "explain this crash"         # piped input
```

---

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/nemakir92/vector-code/main/install.sh | sh
vector doctor          # checks providers, sandbox, config
```

The installer picks the prebuilt binary for your OS and CPU (Linux x86_64/arm64, a static musl build that runs on any distro, and macOS Intel/Apple Silicon). It **verifies the SHA-256 checksum** and installs to `~/.local/bin` without sudo. For Windows, use WSL2.

```bash
curl -fsSL .../install.sh | sh -s -- --version v0.1.0      # pin a version
curl -fsSL .../install.sh | sh -s -- --dir /opt/bin         # custom location
curl -fsSL .../install.sh | sh -s -- --uninstall
VECTOR_DOWNLOAD_BASE=https://mirror.corp/vector sh install.sh   # internal mirror (or file:///dir offline)
```

Recommended extras: `sudo apt install -y bubblewrap ripgrep git` on Linux (bubblewrap enables the shell sandbox), or `brew install ripgrep` on macOS. To upgrade, re-run the install command.

**Publishing releases** (maintainers): set `nemakir92` in `install.sh` and this README, then `git tag v0.1.0 && git push origin v0.1.0`. The `release.yml` workflow then builds all four targets, attaches the `.tar.gz` and `.sha256` files and `install.sh` to the GitHub release, and the curl command starts working.

**From source:** `cargo install --path crates/vector-cli` (Rust 1.91+).

### Behind a corporate proxy or firewall

`vector doctor` runs a network check against your model provider. Vector honours `HTTPS_PROXY`, `HTTP_PROXY` and `NO_PROXY`, and trusts the OS certificate store. If your company inspects TLS (Zscaler, Netskope and similar), add its root CA with `sudo cp corp.crt /usr/local/share/ca-certificates/ && sudo update-ca-certificates`, or point `VECTOR_CA_BUNDLE` (or `SSL_CERT_FILE`) at a PEM file.

## Choose a model

Models are written as `provider/model`. API keys are read only from environment variables and are never stored in settings.

| Provider | Example | Key |
|---|---|---|
| Anthropic | `anthropic/claude-sonnet-5-5` | `ANTHROPIC_API_KEY` |
| OpenAI | `openai/gpt-5` | `OPENAI_API_KEY` |
| OpenRouter | `openrouter/anthropic/claude-opus-5-5` | `OPENROUTER_API_KEY` |
| Ollama (local) | `ollama/qwen2.5-coder:32b` | none |
| LM Studio (local) | `lmstudio/<model>` | none |
| vLLM / llama.cpp / any OpenAI-compatible server | `vllm/<model>` or a custom provider | optional |

```bash
vector -m ollama/qwen2.5-coder:32b
/model openai/gpt-5          # switch mid-session
```

Add your own endpoint in `~/.vector/settings.json`:

```json
{ "providers": { "corp": { "kind": "openai", "base_url": "https://llm.internal/v1", "api_key_env": "CORP_LLM_KEY" } },
  "model": "corp/coder-large", "small_model": "corp/coder-small" }
```

`small_model` is used for context compaction summaries. Check model ids against your provider's current list, since they change often. Local models need solid tool-calling support for agentic work.

## Permission modes

| Mode | Reads | File edits | Shell / network / MCP |
|---|---|---|---|
| `default` | auto | ask | ask (read-only commands such as `git status` run automatically) |
| `accept-edits` | auto | auto inside the workspace | ask |
| `plan` | auto | **denied** | read-only commands only; the agent proposes a plan with `ExitPlanMode` |
| `bypass` | auto | auto | auto. **Requires the OS sandbox.** Hard guards still apply. |

Switch modes with `--permission-mode`, `/mode`, or `/plan`. Pre-approve or block specific actions with rules:

```json
{ "permissions": {
    "allow": ["Bash(cargo test:*)", "Bash(npm run lint)", "Edit(src/**)", "WebFetch(domain:docs.rs)", "mcp__github"],
    "ask":   ["Bash(git push:*)"],
    "deny":  ["Read(./secrets/**)", "Bash(curl:*)"] } }
```

When you approve a prompt with **[a]**, the exact rule being added is shown, and it lasts for the rest of the session.

## Security model (summary)

Every tool call passes through these layers. Details are in [docs/SECURITY.md](docs/SECURITY.md).

1. **Hard guards** that no mode or rule can override. They block `rm -rf /`, `curl | sh`, fork bombs, raw disk writes and reverse shells. They also block writes into `.git/`, Vector's own config and trust store, the permission settings files, `~/.ssh` and other credential directories, and shell rc files. Dangerous but legitimate commands (`sudo`, `git push --force`, `rm -r`, `npm publish`, commands that touch `.env` or keys) always need a human, even in bypass mode.
2. **Rules and modes.** Deny beats everything. Compound commands (`a && b | c`) are split, and every part must be allowed. Command substitution (`$(…)`, backticks) can never be pre-approved.
3. **Workspace confinement.** Paths are canonicalised, so `../` traversal and symlink escapes are caught. Access outside the project root asks first.
4. **OS sandbox for shell commands.** bubblewrap on Linux or Seatbelt on macOS gives a read-only root filesystem with only the workspace and build caches writable, a private `/tmp`, no network by default, and `~/.ssh`, `~/.aws` and similar directories hidden.
5. **Environment scrubbing.** Subprocesses never see your model API keys or other secret-looking variables unless you pass them through.
6. **Secret redaction.** Tool output is scanned for keys, tokens, private keys and connection strings before it reaches the model provider.
7. **Prompt-injection hygiene.** Web and MCP content is wrapped as untrusted data. WebFetch refuses private and metadata IPs (SSRF protection).
8. **Untrusted repositories.** A cloned repo's `.vector/settings.json` cannot run hooks, start MCP servers, add allow-rules, redirect providers or enable bypass until you trust that exact content (`vector trust`). Any later change requires trusting it again.
9. **Edit safety.** Files must be read before they are overwritten, and edits are refused if the file changed on disk since it was read. Session files are stored with `0600` permissions.

## Features

| | |
|---|---|
| **Coding tools** | `Read` (incl. images), `Write`, `Edit` (exact-match, with diff), `Glob`, `Grep` (ripgrep), `Bash`, `WebFetch`, `TodoWrite` |
| **Self-correction** | Errors feed back into the loop. The agent is nudged after the same call fails 3 times, truncated output is continued automatically, and `Stop` hooks can keep the agent working until a check passes (e.g. tests) |
| **Planning & review** | `plan` mode + `ExitPlanMode` approval, `/review`, `/security-review` (always read-only) |
| **Git & PRs** | `/commit`, `/pr` (via `gh`/`glab`), git safety rules, `/snapshot` |
| **Checkpoints** | Automatic per-prompt file checkpoints. `/checkpoints` and `/rewind N` restore files and conversation. `/snapshot` and `/restore` cover whole-tree git snapshots, including changes made by shell commands |
| **Sessions** | JSONL transcripts. Resume with `-c` (latest) or `-r <id>`, and list them with `vector sessions` |
| **Context** | Auto-compaction near the context limit (old output is trimmed first, then older turns are summarised). `/compact [focus]` compacts on demand and `/context` shows usage |
| **Memory** | `VECTOR.md` / `AGENTS.md` / `CLAUDE.md` instruction files (user, repo, nested directories, `VECTOR.local.md`). Persistent memory comes from the `Memory` tool, `# note` lines in the REPL, and `/remember` |
| **Extensibility** | Skills (`SKILL.md`), custom slash commands, subagent definitions, plugins, lifecycle hooks, MCP servers |
| **Agent teams** | `SpawnTeammate` starts long-lived teammates that run **in parallel** with the main agent. They keep their own context and work a **shared task board** (create, claim, dependencies; finishing a task notifies its creator). They talk to each other, to `main` and to you via `SendMessage`. `/agent` lists and switches between agents while they run, and `/team` shows the board |
| **Live steering** | The prompt stays live while agents work. Messages you type are delivered at the agent's next step, and permission requests from any agent are answered at the prompt (`y` / `a` / `n [reason]`) |
| **Subagents** | The `Task` tool runs subagents with fresh context. Several Task calls in one turn run in parallel, and `isolation: "worktree"` gives each one its own git branch |
| **Worktrees** | `vector -w feature-x` runs a whole session in an isolated worktree |
| **MCP** | stdio and Streamable HTTP servers, exposed as `mcp__server__tool`, with `${ENV}` expansion for secrets |
| **Multimodal** | `--image shot.png`, `@screenshot.png` in prompts, and the agent can `Read` images |
| **Headless / CI** | `-p`, `--output-format text|json|stream-json`, `--allowed-tools`, exit codes, `vector loop` for monitoring |
| **SDKs** | Rust (`vector-core` crate) and Python (`python/vector_sdk`) |

## Agent teams

For large work that splits into parallel workstreams, ask for a team, for example "use a team: one teammate on the API, one on the UI, one writing tests". The main agent becomes the **lead**:

```
main ── SpawnTeammate ──► backend  (own context, optional own git worktree)
     ── SpawnTeammate ──► frontend
     ── TeamTaskCreate ─► board: #1 API (backend) · #2 UI (frontend, after #1) · #3 tests
backend: TeamTaskClaim #1 … TeamTaskUpdate #1 done ──► main is notified, #2 unblocks
backend ── SendMessage ──► frontend: "endpoint is GET /api/items, returns {id,name}"
```

* Teammates run concurrently, keep their context between turns, and pick up board tasks when idle. Mail sent to a busy agent arrives at its next step.
* The lead is woken automatically by messages and task completions, so it doesn't poll. A loop guard pauses it after 25 teammate-triggered turns without your input.
* In headless mode (`-p`) the run continues until the team is quiet. If teammates go idle with tasks unfinished, the lead gets a one-time "stalled" report and decides what to do.
* Teammates inherit the permission mode, sandbox, hooks and rules. With `isolation: "worktree"` each one edits on its own branch.
* `/agent` lists every agent (lead, teammates, subagents) with status, tokens and current activity. `/agent backend` replays its recent work and routes your messages to it. `/msg <name> <text>` sends one message, and `/stop <name|all>` stops teammates.
* A team uses more tokens than one agent, so use it for genuinely parallel work and use `Task` for quick lookups. The default cap is 6 teammates.

## Interactive commands

```
/agent  /agent <name>  /team  /msg <name> <text>  /stop <name|all>      y / a / n → answer approvals
/help  /model [p/m]  /mode [m]  /plan  /review  /security-review  /init  /commit  /pr
/compact [focus]  /context  /cost  /checkpoints  /rewind <n>  /snapshot  /snapshots  /restore <ref>
/memory  /remember <fact>  /todos  /skills  /agents  /commands  /mcp  /permissions  /allow <rule>
/sessions  /clear  /exit        # <note> → memory     @file / @image.png → attach     ctrl+c → interrupt
```

## Configuration and extension layout

```
~/.vector/
  settings.json          user settings (trusted)
  VECTOR.md  memory.md   global instructions / memory
  skills/<name>/SKILL.md commands/*.md  agents/*.md
  plugins/<plugin>/      {skills,commands,agents}/ hooks.json mcp.json   (add DISABLED file to switch off)
  trust.json             trusted project settings (by content hash)
  projects/<project>/    sessions/*.jsonl  checkpoints/  memory.md
<repo>/
  VECTOR.md | AGENTS.md | CLAUDE.md        instructions (nested dirs supported)
  .vector/settings.json                    project settings (needs trust for risky keys)
  .vector/settings.local.json              personal, git-ignored
  .vector/{skills,commands,agents}/        also read from .claude/ for compatibility
```

See [`examples/`](examples) for a full `settings.example.json`, hook scripts, a skill, a command, a reviewer subagent, a plugin, and GitHub Actions / GitLab CI pipelines.

### Hooks

Hooks are deterministic shell commands that receive JSON on stdin. Exit code `2` blocks the action and feeds stderr back to the model.

```json
"hooks": {
  "PreToolUse":  [{ "matcher": "Bash", "hooks": [{ "command": "./scripts/vet-command.sh" }] }],
  "PostToolUse": [{ "matcher": "Write|Edit", "hooks": [{ "command": "cargo fmt --all" }] }],
  "Stop":        [{ "hooks": [{ "command": "cargo test -q 2>&1 | tail -20 >&2 || exit 2" }] }]
}
```

Events: `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `Stop`, `SubagentStop`, `PreCompact`.

## Headless & CI

```bash
vector -p "Review this PR for bugs" --permission-mode plan --output-format json
vector -p "Fix lint errors" --permission-mode accept-edits --allowed-tools "Bash(npm run lint:*)" --max-turns 30
vector loop --every 900 "Check CI status of my open PRs and summarise failures"
```

Headless runs never prompt: anything that would ask is denied unless a rule allows it. Ready-made pipelines live in `examples/ci/`, including an **`@vector` mention trigger** for issues and PRs.

## Python SDK

```python
from vector_sdk import query, run_sync, VectorOptions
r = run_sync("Add input validation to api/users.py",
             VectorOptions(model="anthropic/claude-sonnet-5-5", permission_mode="accept-edits",
                           allowed_tools=["Bash(pytest:*)"]))
print(r.result, r.usage)
```

`query()` is an async generator of events (`session_start`, `assistant_text`, `tool_start`, `tool_end`, `permission_denied`, `notice`, `compacted`, `usage`, `agent_status`, `team_message`, `task_updated`, `done`, `result`). Every event carries the `agent` it came from.

## Development

```bash
cargo build && cargo test                         # unit tests (security, checkpoints, providers…)
python3 -m unittest discover python/tests -v      # end-to-end + SDK tests (mock model, no API key)
VECTOR_MOCK_SCRIPT=script.json vector -m mock/x   # drive the agent with a scripted mock model
```

```
crates/vector-core/src/
  agent.rs        the loop: model → permission → hooks → tool → redaction → repeat
  runtime.rs      assembles an Agent (settings, MCP, sessions, subagent factory)
  providers/      anthropic.rs, openai.rs (all OpenAI-compatible servers), mock.rs
  security/       permissions.rs, commands.rs, paths.rs, sandbox.rs, secrets.rs
  team.rs         agent teams: task board, mailboxes, actors, headless driver
  tools/          fs.rs, bash.rs, web.rs, meta.rs (Todo, Skill, Memory, ExitPlanMode, Task, MCP), team.rs
  session.rs checkpoint.rs compaction.rs hooks.rs mcp.rs worktree.rs extensions.rs instructions.rs prompt.rs
crates/vector-cli/src/   main.rs (args, headless, doctor/trust/sessions/loop), repl.rs, term.rs
python/                  vector_sdk/, tests/, examples/echo_mcp_server.py
```

Roadmap and capability status: [docs/ROADMAP.md](docs/ROADMAP.md).
