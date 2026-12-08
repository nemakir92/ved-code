//! Interactive session: REPL, slash commands, @-mentions, interrupts.

use anyhow::Result;
use std::path::PathBuf;
use std::sync::Arc;

use crate::term::{
    self, render_event, Term, TermApprover, BOLD, CYAN, DIM, GREEN, RED, RESET, YELLOW,
};
use crate::{load_image, options, Cli};
use vector_core::config::{self, find_project_root};
use vector_core::extensions::expand_command;
use vector_core::instructions;
use vector_core::security::paths::PathVerdict;
use vector_core::security::permissions::PermissionMode;
use vector_core::session::SessionStore;
use vector_core::tools::Cancel;
use vector_core::types::{AgentEvent, ContentBlock};
use vector_core::{build, Runtime};

const HELP: &str = "\
Slash commands
  /help                 this help
  /model [provider/m]   show or switch model (e.g. ollama/qwen2.5-coder:32b)
  /mode [mode]          show or set permission mode: default | accept-edits | plan | bypass
  /plan                 toggle read-only plan mode
  /review [target]      read-only code review of uncommitted changes (or a branch/PR)
  /security-review      read-only security review of pending changes
  /init                 create or improve VECTOR.md for this repo
  /commit  /pr          commit current changes / open a pull request
  /compact [focus]      summarise older context now
  /context  /cost       context usage / token usage
  /checkpoints          list checkpoints;  /rewind <n>  restore files + conversation
  /snapshot             git snapshot of the whole tree;  /snapshots  /restore <ref>
  /memory               show memory;  /remember <fact>  (or start a line with #)
  /todos  /skills  /agents  /commands  /mcp  /permissions  /allow <rule>
  /sessions  /clear  /exit
Mentions: @path/to/file includes a file; @image.png attaches an image.
Keys: ctrl+c interrupts the agent, ctrl+d exits.";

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

async fn prepare_input(rt: &Runtime, line: &str) -> Vec<ContentBlock> {
    let mut blocks = vec![ContentBlock::Text {
        text: line.to_string(),
    }];
    for tok in line.split_whitespace().filter_map(|t| t.strip_prefix('@')) {
        let tok = tok.trim_end_matches([',', '.', ')', ';']);
        let ctx = &rt.agent.ctx;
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

async fn run_prompt(rt: &mut Runtime, t: &Term, content: Vec<ContentBlock>) {
    t.set_busy(true);
    let r = rt.agent.run(content).await;
    t.set_busy(false);
    if let Err(e) = r {
        let msg = format!("{e:#}");
        if msg.contains("interrupted") {
            t.print(&format!(
                "{YELLOW}⏹ interrupted — tell the agent what to do instead{RESET}"
            ));
        } else {
            t.print(&format!("{RED}error: {msg}{RESET}"));
        }
    }
}

fn git(root: &PathBuf, args: &[&str]) -> Result<String> {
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

pub async fn run(cli: &Cli, cwd: PathBuf, initial: String) -> Result<i32> {
    let t = Term::start();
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
        let a = t.read_line("Trust this project's settings? Review them with `vector trust` first if unsure. [y/N] ").await.unwrap_or_default();
        if a.trim().eq_ignore_ascii_case("y") {
            config::trust::grant(&root, hash)?;
            trust = true;
        }
    }

    let cancel = Cancel::default();
    let verbose = cli.verbose;
    let tr = t.clone();
    let events: vector_core::tools::EventSink =
        Arc::new(move |e: AgentEvent| render_event(&tr, &e, verbose));
    let approver = Arc::new(TermApprover { term: t.clone() });
    let mut opts = options(cli, cwd, approver, events, cancel.clone());
    opts.trust_project = trust;
    let mut rt = build(opts).await?;
    for w in &rt.warnings {
        if trust || !w.contains("untrusted") {
            t.print(&format!("{YELLOW}warning: {w}{RESET}"));
        }
    }

    // ctrl+c while the agent works = interrupt (at the prompt, the line editor handles it).
    {
        let t2 = t.clone();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            loop {
                if tokio::signal::ctrl_c().await.is_err() {
                    return;
                }
                if t2.busy.load(std::sync::atomic::Ordering::SeqCst) {
                    c2.cancel();
                }
            }
        });
    }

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

    let mut images: Vec<ContentBlock> = vec![];
    for p in &cli.image {
        images.push(ContentBlock::Image {
            image: load_image(p)?,
        });
    }
    if !initial.trim().is_empty() {
        let mut c = prepare_input(&rt, &initial).await;
        c.append(&mut images);
        run_prompt(&mut rt, &t, c).await;
    }

    loop {
        let mode = rt.agent.perms().mode();
        let badge = match mode {
            PermissionMode::Plan => format!("{CYAN}[plan]{RESET} "),
            PermissionMode::AcceptEdits => format!("{GREEN}[accept-edits]{RESET} "),
            PermissionMode::Bypass => format!("{RED}[bypass]{RESET} "),
            PermissionMode::Default => String::new(),
        };
        let Some(line) = t.read_line(&format!("{badge}{BOLD}›{RESET} ")).await else {
            break;
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        if let Some(note) = line.strip_prefix('#') {
            instructions::append_memory(&rt.project_dir, note)?;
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
                "clear" => {
                    rt.agent.replace_history(vec![]);
                    t.print(&format!("{DIM}conversation cleared{RESET}"));
                }
                "model" => {
                    if args.is_empty() {
                        t.print(&format!("model: {}", rt.agent.provider_spec));
                    } else {
                        match vector_core::providers::build(&rt.agent.ctx.settings, args) {
                            Ok((p, m)) => {
                                rt.agent.provider = p;
                                rt.agent.model = m;
                                rt.agent.provider_spec = args.to_string();
                                t.print(&format!("{GREEN}switched to {args}{RESET}"));
                            }
                            Err(e) => t.print(&format!("{RED}{e}{RESET}")),
                        }
                    }
                }
                "mode" => match args.parse::<PermissionMode>() {
                    Ok(PermissionMode::Bypass) if vector_core::security::sandbox::detect() == vector_core::security::sandbox::SandboxKind::None && !cli.dangerously_skip_sandbox => {
                        t.print(&format!("{RED}bypass requires an OS sandbox (or --dangerously-skip-sandbox at startup){RESET}"))
                    }
                    Ok(m) => {
                        rt.agent.perms().set_mode(m);
                        t.print(&format!("mode: {m:?}"));
                    }
                    Err(_) if args.is_empty() => t.print(&format!("mode: {:?}", rt.agent.perms().mode())),
                    Err(e) => t.print(&format!("{RED}{e}{RESET}")),
                },
                "plan" => {
                    let m = if rt.agent.perms().mode() == PermissionMode::Plan { PermissionMode::Default } else { PermissionMode::Plan };
                    rt.agent.perms().set_mode(m);
                    t.print(&format!("mode: {m:?}"));
                }
                "compact" => {
                    t.set_busy(true);
                    let r = rt.agent.compact(if args.is_empty() { None } else { Some(args) }).await;
                    t.set_busy(false);
                    if let Err(e) = r {
                        t.print(&format!("{RED}{e}{RESET}"));
                    }
                }
                "context" => {
                    let used = vector_core::compaction::total_tokens(&rt.agent.messages) + rt.agent.system_prompt.len() / 4;
                    let w = rt.agent.ctx.settings.context_window;
                    t.print(&format!("~{used} / {w} tokens ({:.0}%), {} messages", used as f64 * 100.0 / w as f64, rt.agent.messages.len()));
                }
                "cost" => t.print(&format!("tokens this session — input: {}  output: {}", rt.agent.usage.input_tokens, rt.agent.usage.output_tokens)),
                "checkpoints" => {
                    for c in rt.agent.ctx.checkpoints.list() {
                        t.print(&format!("  #{:<3} {}  {} file(s)  {}", c.index, c.created, c.files.len(), c.label));
                    }
                }
                "rewind" => match args.parse::<usize>() {
                    Ok(n) => match rt.agent.rewind(n) {
                        Ok(files) => t.print(&format!("{GREEN}rewound to checkpoint #{n}; restored {} file(s){RESET}", files.len())),
                        Err(e) => t.print(&format!("{RED}{e}{RESET}")),
                    },
                    Err(_) => t.print("usage: /rewind <checkpoint#>  (see /checkpoints)"),
                },
                "snapshot" => {
                    let r = (|| -> Result<String> {
                        let sha = git(&rt.project_root, &["stash", "create", "vector snapshot"])?;
                        let sha = if sha.is_empty() { git(&rt.project_root, &["rev-parse", "HEAD"])? } else { sha };
                        let name = format!("refs/vector/snapshots/{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs());
                        git(&rt.project_root, &["update-ref", &name, &sha])?;
                        Ok(name)
                    })();
                    match r {
                        Ok(n) => t.print(&format!("{GREEN}snapshot saved: {n}{RESET}")),
                        Err(e) => t.print(&format!("{RED}snapshot failed: {e}{RESET}")),
                    }
                }
                "snapshots" => {
                    let r = git(&rt.project_root, &["for-each-ref", "--format=%(refname) %(objectname:short)", "refs/vector/snapshots"]).unwrap_or_default();
                    t.print(if r.is_empty() { "no snapshots" } else { &r });
                }
                "restore" => {
                    if args.is_empty() {
                        t.print("usage: /restore <ref>");
                    } else {
                        let a = t.read_line(&format!("Overwrite tracked files with {args}? [y/N] ")).await.unwrap_or_default();
                        if a.trim().eq_ignore_ascii_case("y") {
                            match git(&rt.project_root, &["checkout", args, "--", "."]) {
                                Ok(_) => t.print(&format!("{GREEN}restored{RESET}")),
                                Err(e) => t.print(&format!("{RED}{e}{RESET}")),
                            }
                        }
                    }
                }
                "memory" => t.print(&instructions::read_memory(&rt.project_dir).unwrap_or_else(|| "(no memory yet)".into())),
                "remember" => {
                    instructions::append_memory(&rt.project_dir, args)?;
                    t.print(&format!("{DIM}saved{RESET}"));
                }
                "todos" => {
                    let todos = rt.agent.ctx.todos.lock().unwrap().clone();
                    t.print(&serde_json::to_string_pretty(&todos).unwrap_or_default());
                }
                "skills" => t.print(&rt.extensions.skills.iter().map(|s| format!("  {} — {}", s.name, s.description)).collect::<Vec<_>>().join("\n")),
                "agents" => t.print(&rt.extensions.agents.iter().map(|s| format!("  {} — {}", s.name, s.description)).collect::<Vec<_>>().join("\n")),
                "commands" => t.print(&rt.extensions.commands.iter().map(|s| format!("  /{} — {} ({})", s.name, s.description, s.source)).collect::<Vec<_>>().join("\n")),
                "mcp" => {
                    let mut lines = vec![];
                    for c in &rt.mcp_clients {
                        let n = rt.agent.tools.iter().filter(|tl| tl.name().starts_with(&format!("mcp__{}__", c.server))).count();
                        lines.push(format!("  {} — {n} tools", c.server));
                    }
                    let joined = lines.join("\n");
                    t.print(if lines.is_empty() { "no MCP servers connected" } else { &joined });
                }
                "permissions" => t.print(&rt.agent.perms().rules_summary()),
                "allow" => {
                    rt.agent.perms().allow_for_session(args);
                    t.print(&format!("allowed for this session: {args}"));
                }
                "sessions" => {
                    for s in SessionStore::list(&rt.project_dir).iter().take(15) {
                        t.print(&format!("  {}  {}  {}", s.id, s.modified, s.preview));
                    }
                    t.print(&format!("{DIM}resume with: vector -r <id>{RESET}"));
                }
                other => {
                    let (prompt, read_only) = if let Some(p) = builtin_prompt(other, args) {
                        p
                    } else if let Some(c) = rt.extensions.commands.iter().find(|c| c.name == other) {
                        (expand_command(&c.body, args), false)
                    } else {
                        t.print(&format!("{RED}unknown command /{other}{RESET} (try /help)"));
                        continue;
                    };
                    let prev = rt.agent.perms().mode();
                    if read_only {
                        rt.agent.perms().set_mode(PermissionMode::Plan);
                    }
                    run_prompt(&mut rt, &t, vec![ContentBlock::Text { text: prompt }]).await;
                    if read_only {
                        rt.agent.perms().set_mode(prev);
                    }
                }
            }
            continue;
        }
        let c = prepare_input(&rt, &line).await;
        run_prompt(&mut rt, &t, c).await;
    }
    if let Some(w) = &rt.worktree {
        t.print(&w.finish());
    }
    let _ = term::RESET;
    Ok(0)
}
