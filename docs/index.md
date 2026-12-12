---
title: Welcome to V-max
hide:
  - navigation
  - toc
---

<div class="vmax-home" markdown>

<p class="vmax-home__logo"><img src="assets/logo.svg" alt="" width="88" height="66"></p>

# Welcome to <span class="vmax-wm" title="V-max"><img class="vmax-wm__v" src="assets/logo.svg" alt="ѵ" width="33" height="24" style="height:0.74em;width:auto;display:inline;vertical-align:-0.02em">мαχ</span>

<p class="vmax-home__tagline">The secure, model-agnostic coding agent, for your terminal, your editor and your team.</p>

<p class="vmax-home__by">Created by <a href="https://github.com/nemakir92">Kiran Nemade</a></p>

[Get started](getting-started.md){ .md-button .md-button--primary }
[User guide](user-guide.md){ .md-button }
[GitHub](https://github.com/nemakir92/vmax){ .md-button }

</div>

V-max is an agentic coding harness written in Rust. You bring the model (Anthropic, OpenAI,
OpenRouter, or a local server such as Ollama or vLLM), and V-max supplies the agent loop, tools,
permission system, OS sandbox, memory and integrations.

## Where to get started

- **New to V-max?** [Install it and run your first session](getting-started.md).
- **Using it every day?** The [user guide](user-guide.md) covers models, permission modes,
  features, agent teams, `/usage` and budgets, and every command.
- **Setting it up for a team?** Read [V-max Server](server.md), then deploy it with
  [V-max Server on AWS](aws.md).
- **Running it in a company?** See [administration](admin.md) and the
  [security model](SECURITY.md).
- **Building on it?** The [`vmax serve` protocol](PROTOCOL.md) drives V-max from an editor or a
  tool of your own.

## Where it runs

<div class="grid cards" markdown>

-   :material-console:{ .lg .middle } **Terminal**

    ---

    A full-screen interface, `--classic`, or headless with `-p` for scripts and CI.

-   :material-microsoft-visual-studio-code:{ .lg .middle } **VS Code**

    ---

    A chat panel with side-by-side diff review, through `vmax serve`.

-   :material-account-group:{ .lg .middle } **Your team's browser**

    ---

    V-max Server: single sign-on, a sandbox per person, shared model keys with budgets.

-   :material-clock-outline:{ .lg .middle } **In the background**

    ---

    Scheduled jobs with `vmax daemon`, and disposable containers with `vmax cloud run`.

</div>

## What makes it different

- **Secure by default.** Hard guards no mode can override, an OS sandbox for shell commands
  (bubblewrap or Seatbelt), environment scrubbing, secret redaction and prompt-injection
  hygiene. The agent can never read your API keys.
- **Any model.** Anthropic, OpenAI, OpenRouter, Ollama, LM Studio, vLLM, llama.cpp, or any
  OpenAI-compatible endpoint, switched mid-session with `/model`.
- **Agent teams.** Long-lived teammates work in parallel on a shared task board, with
  subagents, worktrees and live steering.
- **Knows what it costs.** Live session cost, `/usage` with forecasts and cache savings, and
  daily or monthly budgets.
- **Extensible.** Skills, slash commands, hooks, plugins and MCP servers.

## Further reading

- [Changelog](changelog.md): what's new in each release
- [Roadmap and capability status](ROADMAP.md)
- [Report a bug or ask a question](https://github.com/nemakir92/vmax/issues)
