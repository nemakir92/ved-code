# Venus Code

Venus Code is a secure, model-agnostic agentic coding harness written in Rust. You bring the model
(Anthropic, OpenAI, OpenRouter, or a local server such as Ollama), and Venus supplies the agent
loop, tools, permission system, OS sandbox, memory and integrations.

It runs:

- in your **terminal**: a full-screen interface, or `--classic`, or headless with `-p` for scripts and CI;
- in **VS Code**: a chat panel with side-by-side diff review;
- in the **background**: scheduled jobs with `venus daemon`;
- in **disposable containers**: `venus cloud run`, where your API keys never enter the container.

Everything the agent does goes through the same safety layers: permission modes and rules, hard
guards that no mode can override, an OS sandbox for shell commands, secret redaction, and
untrusted-content wrapping. For organisations there are managed policies, an audit log and
OpenTelemetry export.

Start with [Getting started](getting-started.md).
