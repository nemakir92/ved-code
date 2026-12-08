//! Interactive session. Agents run as background actors, so the prompt stays live: you can
//! steer the running agent, switch between agents with /agent, talk to teammates, and answer
//! permission requests (y / a / n) while work continues.

use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::term::{
    render_event, Input, Term, TermApprover, BOLD, CYAN, DIM, GREEN, MAGENTA, RED, RESET, YELLOW,
};
use crate::{load_image, options, Cli};
use vector_core::config::{self, find_project_root};
use vector_core::extensions::expand_command;
use vector_core::instructions;
use vector_core::security::paths::PathVerdict;
use vector_core::security::permissions::PermissionMode;
use vector_core::session::SessionStore;
use vector_core::team::{self, MemberState, LEAD, USER};
use vector_core::tools::{Cancel, ToolCtx};
use vector_core::types::{AgentEvent, ContentBlock};
use vector_core::{build, Runtime};

const HELP: &str = "\
Talking to agents
  just type             message the focused agent (main by default); works while it is running —
                        your message is delivered at its next step (steering)
  y / a / n [reason]    answer the oldest pending permission request
  ctrl+c                interrupt the focused agent      ctrl+d  exit
Agents & teams
  /agent                list agents (main, teammates, subagents) with status and activity
  /agent <name>         switch focus: replay its recent activity; your messages now go to it
  /team                 team members and the shared task board
  /msg <name> <text>    send one message without switching focus
  /stop <name|all>      stop a teammate
Session
  /model [provider/m]   show or switch model        /mode [mode]  default|accept-edits|plan|bypass
  /plan                 toggle read-only plan mode  /review [target]  /security-review  /init  /commit  /pr
  /compact [focus]      /context  /cost  /checkpoints  /rewind <n>  /snapshot  /snapshots  /restore <ref>
  /memory  /remember <fact> (or '# fact')  /todos  /skills  /agents (types)  /commands  /mcp
  /permissions  /allow <rule>  /sessions  /clear  /help  /exit
Mentions: @path/to/file includes a file; @image.png attaches an image.";

fn builtin_prompt(name: &str, args: &str) -> Option<(String, bool)> {
    // (prompt, read_only)
    let p = match name {
        "init" => ("Analyze this codebase and create (or improve, if it exists) a concise VECTOR.md at the project root for future agent sessions: \
            exact build / test / lint / run commands (verify them), architecture overview and key directories, coding conventions, and gotchas. \
            Don't list obvious things. If AGENTS.md or CLAUDE.md exist, incorporate their important content.".to_string(), false),
        "review" => (format!("Do a thorough code review of {}. Use git to see the changes. Look for: correctness bugs, edge cases, security issues, \
            concurrency problems, error handling, performance, missing/weak tests, and inconsistency with the codebase's conventions. \
            Do NOT modify anything. Report findings ranked by severity with file:line, a concrete failure scenario, and a suggested fix. \
            Say clearly if you found nothing significant.",
            if args.is_empty() { "the current uncommitted changes (git diff HEAD plus untracked files)".to_string() } else { args.to_string() }), true),
        "security-review" => ("Perform a security review of the pending changes on this branch (git diff against the default branch, plus uncommitted changes). \
            Focus on injection, authn/authz flaws, secrets in code, unsafe deserialization, path traversal, SSRF, insecure crypto, dependency risks. \
            Only report issues with a plausible exploit path, ranked by severity with file:line and remediation. Do not modify files.".to_string(), true),
        "commit" => (format!("Create a git commit for the current changes. Run git status, git diff and git log -5 to match message style. \
            Stage only relevant files (never secrets or build artifacts). Write a concise message explaining why. Don't push. {args}"), false),
        "pr" => (format!("Open a pull request for the current work. If on the default branch, create a descriptive branch first. Commit any pending relevant changes, \
            push with `git push -u origin HEAD`, then create the PR with `gh pr create` (or `glab mr create` for GitLab) with a clear title and a body containing \
            a summary and a test plan. Return the PR URL. {args}"), false),
        _ => return None,
    };
    Some(p)
}

fn prepare_input(ctx: &ToolCtx, line: &str) -> Vec<ContentBlock> {
    let mut blocks = vec![ContentBlock::Text {
        text: line.to_string(),
    }];
    for tok in line.split_whitespace().filter_map(|t| t.strip_prefix('@')) {
        let tok = tok.trim_end_matches([',', '.', ')', ';']);
        let path = ctx.resolve(tok);
        if !path.is_file() {
            continue;
        }
        if let PathVerdict::Deny(_) = ctx.perms.paths.check_read(&path) {
            continue;
        }
        if let Ok(img) = load_image(&path) {
            blocks.push(ContentBlock::Image { image: img });
        } else if let Ok(text) = std::fs::read_to_string(&path) {
            if text.len() <= 100_000 {
                ctx.mark_read(&path);
                blocks.push(ContentBlock::Text {
                    text: format!("<file path=\"{}\">\n{}\n</file>", path.display(), text),
                });
            }
        }
    }
    blocks
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let o = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()?;
    anyhow::ensure!(
        o.status.success(),
        "{}",
        String::from_utf8_lossy(&o.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

fn agent_list(t: &Term, tm: &team::Team) -> String {
    let focus = t.focus();
    let mut th = t.threads.lock().unwrap().clone();
    for m in tm.members() {
        let e = th.entry(m.name.clone()).or_default();
        e.kind = if m.name == LEAD {
            "lead".into()
        } else {
            "teammate".into()
        };
        e.status = match m.state {
            MemberState::Running => "running".into(),
            MemberState::Idle => "idle".into(),
            MemberState::Stopped => "stopped".into(),
        };
        if e.activity.is_empty() || m.state != MemberState::Running {
            e.activity = m.activity.clone();
        }
    }
    let mut out = format!(
        "{DIM}   {:<22} {:<9} {:<9} {:>9}  activity{RESET}\n",
        "agent", "kind", "status", "tokens"
    );
    for (name, i) in th {
        let mark = if name == focus {
            format!("{CYAN}→{RESET}")
        } else {
            " ".into()
        };
        let st = match i.status.as_str() {
            "running" => format!("{GREEN}{:<9}{RESET}", "running"),
            s => format!("{DIM}{:<9}{RESET}", s),
        };
        out += &format!(
            " {mark} {:<22} {:<9} {st} {:>9}  {DIM}{}{RESET}\n",
            name,
            i.kind,
            i.tokens,
            i.activity.chars().take(60).collect::<String>()
        );
    }
    out
}

pub async fn run(cli: &Cli, cwd: PathBuf, initial: String) -> Result<i32> {
    let t = Term::start(cli.verbose);
    let root = find_project_root(&std::fs::canonicalize(&cwd)?);

    // Trust gate for project settings that can execute code.
    let mut trust = cli.trust_project;
    let loaded = config::load(&root, false)?;
    if let (Some(hash), false, false) =
        (&loaded.project_settings_hash, loaded.project_trusted, trust)
    {
        t.print(&format!(
            "{YELLOW}This project has .vector/settings.json that may run hooks, start MCP servers, or add allow-rules.{RESET}\n{}",
            loaded.warnings.iter().map(|w| format!("  • {w}")).collect::<Vec<_>>().join("\n")
        ));
        if let Input::Line(a) = t.read_line("Trust this project's settings? Review them with `vector trust` first if unsure. [y/N] ").await {
            if a.trim().eq_ignore_ascii_case("y") {
                config::trust::grant(&root, hash)?;
                trust = true;
            }
        }
    }

    let cancel = Cancel::default();
    let tr = t.clone();
    let events: vector_core::tools::EventSink =
        Arc::new(move |e: AgentEvent| render_event(&tr, &e));
    let approver = Arc::new(TermApprover { term: t.clone() });
    let mut opts = options(cli, cwd, approver, events, cancel);
    opts.trust_project = trust;
    let rt = build(opts).await?;
    for w in &rt.warnings {
        if trust || !w.contains("untrusted") {
            t.print(&format!("{YELLOW}warning: {w}{RESET}"));
        }
    }

    // Banner
    let sid = rt
        .agent
        .session
        .as_ref()
        .map(|s| s.id.clone())
        .unwrap_or_default();
    let mode_s = format!("{:?}", rt.agent.perms().mode())
        .to_lowercase()
        .replace("acceptedits", "accept-edits");
    let sandbox_s = match vector_core::security::sandbox::detect() {
        _ if cli.dangerously_skip_sandbox => "off".to_string(),
        vector_core::security::sandbox::SandboxKind::Bubblewrap => "bubblewrap".into(),
        vector_core::security::sandbox::SandboxKind::Seatbelt => "seatbelt".into(),
        vector_core::security::sandbox::SandboxKind::None => "unavailable".into(),
    };
    let has_instr =
        !vector_core::instructions::instruction_files(&rt.project_root, &rt.agent.ctx.cwd)
            .is_empty();
    t.print(&crate::banner::render(&crate::banner::BannerInfo {
        version: env!("CARGO_PKG_VERSION"),
        model: &rt.agent.provider_spec,
        mode: &mode_s,
        sandbox: &sandbox_s,
        cwd: &rt.agent.ctx.cwd,
        session: &sid[..sid.len().min(8)],
        resumed: rt.agent.messages.len(),
        has_instructions: has_instr,
    }));

    let Runtime {
        agent,
        team: tm,
        project_root,
        project_dir,
        extensions,
        mcp_clients,
        worktree: session_wt,
        ..
    } = rt;
    let ctx = agent.ctx.clone();
    let perms = ctx.perms.clone();
    let tool_names: Vec<String> = agent.tools.iter().map(|x| x.name()).collect();
    let agent = Arc::new(tokio::sync::Mutex::new(agent));
    let main_actor = team::spawn_actor(tm.clone(), agent.clone(), LEAD.to_string(), None);

    let mut first: Vec<ContentBlock> = vec![];
    if !initial.trim().is_empty() {
        first = prepare_input(&ctx, &initial);
    }
    for p in &cli.image {
        first.push(ContentBlock::Image {
            image: load_image(p)?,
        });
    }
    if !first.is_empty() {
        let _ = tm.send(USER, LEAD, first, false);
    }

    let busy_msg =
        format!("{YELLOW}main is busy — try again when it is idle (ctrl+c interrupts it){RESET}");

    loop {
        let focus = t.focus();
        let badge = match perms.mode() {
            PermissionMode::Plan => format!("{CYAN}[plan]{RESET} "),
            PermissionMode::AcceptEdits => format!("{GREEN}[accept-edits]{RESET} "),
            PermissionMode::Bypass => format!("{RED}[bypass]{RESET} "),
            PermissionMode::Default => String::new(),
        };
        let pend = t.pending_count();
        let pend_s = if pend > 0 {
            format!(
                "{YELLOW}[{pend} approval{} · y/a/n]{RESET} ",
                if pend > 1 { "s" } else { "" }
            )
        } else {
            String::new()
        };
        let to = if focus == LEAD {
            String::new()
        } else {
            format!("{MAGENTA}→{focus}{RESET} ")
        };
        let line = match t
            .read_line(&format!("{badge}{pend_s}{to}{BOLD}›{RESET} "))
            .await
        {
            Input::Eof => break,
            Input::Interrupt => {
                match tm.cancel_of(&focus) {
                    Some(c)
                        if tm
                            .members()
                            .iter()
                            .any(|m| m.name == focus && m.state == MemberState::Running) =>
                    {
                        c.cancel();
                        t.print(&format!("{YELLOW}⏹ interrupting {focus} — type what it should do instead{RESET}"));
                    }
                    _ => t.print(&format!(
                        "{DIM}(nothing running in {focus}; ctrl+d exits){RESET}"
                    )),
                }
                continue;
            }
            Input::Line(l) => l.trim().to_string(),
        };
        if line.is_empty() {
            continue;
        }
        if t.pending_count() > 0 && t.answer(&line) {
            continue;
        }
        if let Some(note) = line.strip_prefix('#') {
            instructions::append_memory(&project_dir, note)?;
            t.print(&format!("{DIM}saved to project memory{RESET}"));
            continue;
        }
        if let Some(cmdline) = line.strip_prefix('/') {
            let (name, args) = cmdline
                .split_once(' ')
                .map(|(a, b)| (a, b.trim()))
                .unwrap_or((cmdline, ""));
            match name {
                "exit" | "quit" => break,
                "help" => t.print(HELP),
                "agent" => {
                    if args.is_empty() {
                        t.print(&agent_list(&t, &tm));
                        t.print(&format!("{DIM}switch with /agent <name>{RESET}"));
                    } else {
                        let known = tm.is_member(args) || t.threads.lock().unwrap().contains_key(args);
                        if !known {
                            t.print(&format!("{RED}no agent named '{args}'{RESET} (see /agent)"));
                            continue;
                        }
                        *t.focus.lock().unwrap() = args.to_string();
                        let hist = t.history(args, 30);
                        t.print(&format!("{CYAN}━━ {args} ━━{RESET} {DIM}(last {} entries){RESET}", hist.len()));
                        for h in hist {
                            t.print(&h);
                        }
                        if args == LEAD {
                            t.print(&format!("{DIM}You're talking to main again.{RESET}"));
                        } else if tm.is_member(args) {
                            t.print(&format!("{DIM}You're now talking to {args}. /agent main to switch back.{RESET}"));
                        } else {
                            t.print(&format!("{DIM}{args} is a one-shot subagent: you can watch it, but not message it.{RESET}"));
                        }
                    }
                }
                "team" => t.print(&tm.board_text()),
                "msg" => match args.split_once(' ') {
                    Some((to, text)) => match tm.send(USER, to, prepare_input(&ctx, text), false) {
                        Ok(r) => t.print(&format!("{DIM}{r}{RESET}")),
                        Err(e) => t.print(&format!("{RED}{e}{RESET}")),
                    },
                    None => t.print("usage: /msg <agent> <message>"),
                },
                "stop" => {
                    if args == "all" {
                        for m in tm.members().into_iter().filter(|m| m.name != LEAD) {
                            tm.request_stop(&m.name);
                        }
                        t.print(&format!("{DIM}stopping all teammates{RESET}"));
                    } else if tm.request_stop(args) {
                        t.print(&format!("{DIM}stopping {args}{RESET}"));
                    } else {
                        t.print(&format!("{RED}no teammate named '{args}'{RESET}"));
                    }
                }
                "clear" => match agent.try_lock() {
                    Ok(mut a) => {
                        a.replace_history(vec![]);
                        t.print(&format!("{DIM}conversation cleared{RESET}"));
                    }
                    Err(_) => t.print(&busy_msg),
                },
                "model" => {
                    if args.is_empty() {
                        match agent.try_lock() {
                            Ok(a) => t.print(&format!("model: {}", a.provider_spec)),
                            Err(_) => t.print(&busy_msg),
                        }
                    } else {
                        match (vector_core::providers::build(&ctx.settings, args), agent.try_lock()) {
                            (Ok((p, m)), Ok(mut a)) => {
                                a.provider = p;
                                a.model = m;
                                a.provider_spec = args.to_string();
                                t.print(&format!("{GREEN}main switched to {args}{RESET} {DIM}(new teammates use it too){RESET}"));
                            }
                            (Err(e), _) => t.print(&format!("{RED}{e}{RESET}")),
                            (_, Err(_)) => t.print(&busy_msg),
                        }
                    }
                }
                "mode" => match args.parse::<PermissionMode>() {
                    Ok(PermissionMode::Bypass)
                        if vector_core::security::sandbox::detect() == vector_core::security::sandbox::SandboxKind::None && !cli.dangerously_skip_sandbox =>
                    {
                        t.print(&format!("{RED}bypass requires an OS sandbox (or --dangerously-skip-sandbox at startup){RESET}"))
                    }
                    Ok(m) => {
                        perms.set_mode(m);
                        t.print(&format!("mode: {m:?}"));
                    }
                    Err(_) if args.is_empty() => t.print(&format!("mode: {:?}", perms.mode())),
                    Err(e) => t.print(&format!("{RED}{e}{RESET}")),
                },
                "plan" => {
                    let m = if perms.mode() == PermissionMode::Plan { PermissionMode::Default } else { PermissionMode::Plan };
                    perms.set_mode(m);
                    t.print(&format!("mode: {m:?}"));
                }
                "compact" => match agent.try_lock() {
                    Ok(mut a) => {
                        t.print(&format!("{DIM}compacting…{RESET}"));
                        if let Err(e) = a.compact(if args.is_empty() { None } else { Some(args) }).await {
                            t.print(&format!("{RED}{e}{RESET}"));
                        }
                    }
                    Err(_) => t.print(&busy_msg),
                },
                "context" => match agent.try_lock() {
                    Ok(a) => {
                        let used = vector_core::compaction::total_tokens(&a.messages) + a.system_prompt.len() / 4;
                        let w = ctx.settings.context_window;
                        t.print(&format!("main: ~{used} / {w} tokens ({:.0}%), {} messages", used as f64 * 100.0 / w as f64, a.messages.len()));
                    }
                    Err(_) => t.print(&busy_msg),
                },
                "cost" => {
                    let th = t.threads.lock().unwrap().clone();
                    let total: u64 = th.values().map(|x| x.tokens).sum();
                    let mut s = format!("tokens this session (all agents): {total}\n");
                    for (n, i) in th {
                        s += &format!("  {n:<22} {}\n", i.tokens);
                    }
                    t.print(&s);
                }
                "checkpoints" => {
                    for c in ctx.checkpoints.list() {
                        t.print(&format!("  #{:<3} {}  {} file(s)  {}", c.index, c.created, c.files.len(), c.label));
                    }
                }
                "rewind" => match (args.parse::<usize>(), agent.try_lock()) {
                    (Ok(n), Ok(mut a)) => match a.rewind(n) {
                        Ok(files) => t.print(&format!("{GREEN}rewound to checkpoint #{n}; restored {} file(s){RESET}", files.len())),
                        Err(e) => t.print(&format!("{RED}{e}{RESET}")),
                    },
                    (Err(_), _) => t.print("usage: /rewind <checkpoint#>  (see /checkpoints)"),
                    (_, Err(_)) => t.print(&busy_msg),
                },
                "snapshot" => {
                    let r = (|| -> Result<String> {
                        let sha = git(&project_root, &["stash", "create", "vector snapshot"])?;
                        let sha = if sha.is_empty() { git(&project_root, &["rev-parse", "HEAD"])? } else { sha };
                        let name = format!("refs/vector/snapshots/{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs());
                        git(&project_root, &["update-ref", &name, &sha])?;
                        Ok(name)
                    })();
                    match r {
                        Ok(n) => t.print(&format!("{GREEN}snapshot saved: {n}{RESET}")),
                        Err(e) => t.print(&format!("{RED}snapshot failed: {e}{RESET}")),
                    }
                }
                "snapshots" => {
                    let r = git(&project_root, &["for-each-ref", "--format=%(refname) %(objectname:short)", "refs/vector/snapshots"]).unwrap_or_default();
                    t.print(if r.is_empty() { "no snapshots" } else { &r });
                }
                "restore" => {
                    if args.is_empty() {
                        t.print("usage: /restore <ref>");
                    } else if let Input::Line(a) = t.read_line(&format!("Overwrite tracked files with {args}? [y/N] ")).await {
                        if a.trim().eq_ignore_ascii_case("y") {
                            match git(&project_root, &["checkout", args, "--", "."]) {
                                Ok(_) => t.print(&format!("{GREEN}restored{RESET}")),
                                Err(e) => t.print(&format!("{RED}{e}{RESET}")),
                            }
                        }
                    }
                }
                "memory" => t.print(&instructions::read_memory(&project_dir).unwrap_or_else(|| "(no memory yet)".into())),
                "remember" => {
                    instructions::append_memory(&project_dir, args)?;
                    t.print(&format!("{DIM}saved{RESET}"));
                }
                "todos" => {
                    let todos = ctx.todos.lock().unwrap().clone();
                    t.print(&serde_json::to_string_pretty(&todos).unwrap_or_default());
                }
                "skills" => t.print(&extensions.skills.iter().map(|s| format!("  {} — {}", s.name, s.description)).collect::<Vec<_>>().join("\n")),
                "agents" => t.print(&extensions.agents.iter().map(|s| format!("  {} — {}", s.name, s.description)).collect::<Vec<_>>().join("\n")),
                "commands" => t.print(&extensions.commands.iter().map(|s| format!("  /{} — {} ({})", s.name, s.description, s.source)).collect::<Vec<_>>().join("\n")),
                "mcp" => {
                    let mut lines = vec![];
                    for c in &mcp_clients {
                        let n = tool_names.iter().filter(|tl| tl.starts_with(&format!("mcp__{}__", c.server))).count();
                        lines.push(format!("  {} — {n} tools", c.server));
                    }
                    let joined = lines.join("\n");
                    t.print(if lines.is_empty() { "no MCP servers connected" } else { &joined });
                }
                "permissions" => t.print(&perms.rules_summary()),
                "allow" => {
                    perms.allow_for_session(args);
                    t.print(&format!("allowed for this session: {args}"));
                }
                "sessions" => {
                    for s in SessionStore::list(&project_dir).iter().take(15) {
                        t.print(&format!("  {}  {}  {}", s.id, s.modified, s.preview));
                    }
                    t.print(&format!("{DIM}resume with: vector -r <id>{RESET}"));
                }
                other => {
                    let (prompt, read_only) = if let Some(p) = builtin_prompt(other, args) {
                        p
                    } else if let Some(c) = extensions.commands.iter().find(|c| c.name == other) {
                        (expand_command(&c.body, args), false)
                    } else {
                        t.print(&format!("{RED}unknown command /{other}{RESET} (try /help)"));
                        continue;
                    };
                    let _ = tm.send(USER, LEAD, vec![ContentBlock::Text { text: prompt }], read_only);
                }
            }
            continue;
        }

        // Plain message → focused agent (delivered now if idle, or at its next step if running).
        if !tm.is_member(&focus) {
            t.print(&format!(
                "{RED}{focus} can't receive messages{RESET} — /agent main to switch back"
            ));
            continue;
        }
        if let Err(e) = tm.send(USER, &focus, prepare_input(&ctx, &line), false) {
            t.print(&format!("{RED}{e}{RESET}"));
        } else if tm
            .members()
            .iter()
            .any(|m| m.name == focus && m.state == MemberState::Running)
        {
            t.print(&format!(
                "{DIM}↳ queued for {focus}; delivered at its next step{RESET}"
            ));
        }
    }

    t.print(&format!("{DIM}shutting down…{RESET}"));
    if let Some(c) = tm.cancel_of(LEAD) {
        c.cancel();
    }
    tm.shutdown().await;
    main_actor.abort();
    if let Some(w) = &session_wt {
        t.print(&w.finish());
    }
    Ok(0)
}
