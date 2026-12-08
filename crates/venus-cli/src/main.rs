//! `venus` — the Venus Code command-line interface.

mod banner;
mod eval;
mod login;
mod repl;
mod session;
mod term;
mod tracker;
mod tui;
mod update;
mod wizard;

use anyhow::{Context, Result};
use base64::Engine;
use clap::{Parser, Subcommand, ValueEnum};
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::sync::Arc;

use venus_core::config::{self, find_project_root};
use venus_core::security::permissions::PermissionMode;
use venus_core::security::sandbox;
use venus_core::session::SessionStore;
use venus_core::tools::{Cancel, DenyAllApprover};
use venus_core::types::{AgentEvent, ContentBlock, ImageData, Usage};
use venus_core::{build, RuntimeOptions};

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq)]
enum OutputFormat {
    Text,
    Json,
    StreamJson,
}

#[derive(Parser, Debug)]
#[command(
    name = "venus",
    version,
    about = "Venus Code — a secure, model-agnostic coding agent"
)]
struct Cli {
    /// Initial prompt (interactive) or the task to run (with -p)
    prompt: Option<String>,
    /// Headless: run the prompt non-interactively and print the result
    #[arg(short = 'p', long = "print")]
    print: bool,
    #[arg(long, value_enum, default_value = "text")]
    output_format: OutputFormat,
    /// With stream-json: also emit text_delta events while replies are being written
    #[arg(long)]
    include_partial_messages: bool,
    /// Model as provider/model, e.g. anthropic/claude-sonnet-5-5, openai/gpt-5, ollama/qwen2.5-coder:32b
    #[arg(short, long, global = true)]
    model: Option<String>,
    /// default | accept-edits | plan | bypass
    #[arg(long)]
    permission_mode: Option<PermissionMode>,
    /// Permission rules to allow, e.g. "Bash(cargo test:*)" "Edit"
    #[arg(long, num_args = 1..)]
    allowed_tools: Vec<String>,
    /// Permission rules to deny
    #[arg(long, num_args = 1..)]
    disallowed_tools: Vec<String>,
    /// Extra directories the agent may access
    #[arg(long, num_args = 1..)]
    add_dir: Vec<PathBuf>,
    /// Continue the most recent session in this project
    #[arg(short = 'c', long = "continue")]
    continue_latest: bool,
    /// Resume a specific session id
    #[arg(short, long)]
    resume: Option<String>,
    /// Run this session in a new isolated git worktree
    #[arg(short, long)]
    worktree: Option<String>,
    #[arg(long)]
    max_turns: Option<usize>,
    /// Attach image(s) to the first prompt
    #[arg(long, num_args = 1..)]
    image: Vec<PathBuf>,
    /// Honour this project's .venus/settings.json (hooks, MCP, allow rules) without asking
    #[arg(long)]
    trust_project: bool,
    /// Run shell commands without the OS sandbox. Only inside disposable containers/VMs.
    #[arg(long)]
    dangerously_skip_sandbox: bool,
    /// Show full tool output
    #[arg(short, long)]
    verbose: bool,
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Use the classic line-based prompt instead of the full-screen interface
    #[arg(long)]
    classic: bool,
    /// Don't save this session to disk (used by `venus eval`)
    #[arg(long, hide = true)]
    no_session_persistence: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// List sessions for this project
    Sessions,
    /// Review and trust this project's .venus/settings.json
    Trust,
    /// Diagnose configuration, providers and sandbox
    Doctor,
    /// Store an API key securely (OS keychain, or a file only you can read)
    Login {
        /// anthropic | openai | openrouter | any configured provider
        provider: Option<String>,
    },
    /// Remove stored API keys (all, or one provider)
    Logout { provider: Option<String> },
    /// Show which API keys are available and where they come from
    Auth,
    /// Guided setup: provider, key, default model, system check
    Setup,
    /// Update venus to the latest release (verifies the checksum)
    Update {
        /// Only check whether an update is available
        #[arg(long)]
        check: bool,
        /// Install a specific version, e.g. 0.4.0
        #[arg(long)]
        version: Option<String>,
        /// Reinstall even if already up to date
        #[arg(long)]
        force: bool,
    },
    /// Measure the agent on a task suite (`smoke` = built-in), or produce SWE-bench predictions
    Eval {
        /// Suite file (JSON) or `smoke`
        suite: Option<String>,
        /// Generate predictions for these SWE-bench instances (JSONL) instead
        #[arg(long)]
        swebench: Option<PathBuf>,
        /// Only the first N SWE-bench instances
        #[arg(long)]
        limit: Option<usize>,
        /// Run tasks whose id contains this (repeatable)
        #[arg(long = "task")]
        only: Vec<String>,
        /// Tasks in parallel
        #[arg(short, long, default_value_t = 2)]
        jobs: usize,
        /// Run each task N times (pass rates over repeats)
        #[arg(long, default_value_t = 1)]
        repeat: usize,
        /// Output directory (default: ./venus-eval-<suite>-<time>)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Keep the working directories of passing runs too
        #[arg(long)]
        keep: bool,
        /// Apply each task's reference solution instead of running the agent (validates a suite)
        #[arg(long)]
        oracle: bool,
    },
    /// Re-run a headless prompt on an interval (monitoring / babysitting loops)
    Loop {
        /// Interval in seconds
        #[arg(long, default_value_t = 600)]
        every: u64,
        /// Stop after N iterations (0 = forever)
        #[arg(long, default_value_t = 0)]
        times: u64,
        prompt: String,
    },
}

pub fn load_image(p: &std::path::Path) -> Result<ImageData> {
    let bytes = std::fs::read(p).with_context(|| format!("reading {}", p.display()))?;
    let mt = match p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => anyhow::bail!("unsupported image type: {}", p.display()),
    };
    Ok(ImageData {
        media_type: mt.into(),
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

fn options(
    cli: &Cli,
    cwd: PathBuf,
    approver: Arc<dyn venus_core::tools::Approver>,
    events: venus_core::tools::EventSink,
    cancel: Cancel,
) -> RuntimeOptions {
    let mut o = RuntimeOptions::new(cwd, approver, events);
    o.model = cli.model.clone();
    o.mode = cli.permission_mode;
    o.allowed_tools = cli.allowed_tools.clone();
    o.disallowed_tools = cli.disallowed_tools.clone();
    o.add_dirs = cli.add_dir.clone();
    o.resume = cli.resume.clone();
    o.continue_latest = cli.continue_latest;
    o.trust_project = cli.trust_project;
    o.dangerously_skip_sandbox = cli.dangerously_skip_sandbox;
    o.worktree = cli.worktree.clone();
    o.max_turns = cli.max_turns;
    o.persist_session = !cli.no_session_persistence;
    o.cancel = cancel;
    o
}

async fn run_headless(cli: &Cli, cwd: PathBuf, prompt: String) -> Result<i32> {
    let fmt = cli.output_format;
    let root = find_project_root(&std::fs::canonicalize(&cwd)?);
    let tracker = tracker::Tracker::new(
        config::load(&root, cli.trust_project)
            .map(|l| l.settings)
            .unwrap_or_default(),
    );
    let tr = tracker.clone();
    let partial = cli.include_partial_messages;
    let events: venus_core::tools::EventSink = Arc::new(move |e: AgentEvent| {
        tr.on_event(&e);
        if !partial
            && matches!(
                e,
                AgentEvent::TextDelta { .. } | AgentEvent::StreamReset { .. }
            )
        {
            return;
        }
        match fmt {
            OutputFormat::StreamJson => {
                println!("{}", serde_json::to_string(&e).unwrap_or_default())
            }
            OutputFormat::Text => match &e {
                AgentEvent::Notice { message } => eprintln!("! {message}"),
                AgentEvent::PermissionDenied { tool, reason, .. } => {
                    eprintln!("✗ {tool}: {reason}")
                }
                AgentEvent::ToolStart { agent, name, .. } => {
                    if agent == "main" {
                        eprintln!("● {name}")
                    } else {
                        eprintln!("● [{agent}] {name}")
                    }
                }
                AgentEvent::TeamMessage { from, to, text } => {
                    eprintln!("✉ {from} → {to}: {}", text.lines().next().unwrap_or(""))
                }
                _ => {}
            },
            OutputFormat::Json => {}
        }
    });
    let cancel = Cancel::default();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        c2.cancel();
    });
    let mut rt = build(options(cli, cwd, Arc::new(DenyAllApprover), events, cancel)).await?;
    for w in &rt.warnings {
        eprintln!("warning: {w}");
    }
    let mut content = vec![ContentBlock::Text { text: prompt }];
    for p in &cli.image {
        content.push(ContentBlock::Image {
            image: load_image(p)?,
        });
    }
    let session_id = rt
        .agent
        .session
        .as_ref()
        .map(|s| s.id.clone())
        .unwrap_or_default();
    let res = match rt.agent.run(content).await {
        Ok(first) => venus_core::team::drive_until_quiet(&mut rt.agent, &rt.team, first).await,
        Err(e) => {
            rt.team.shutdown().await;
            Err(e)
        }
    };
    let usage: Usage = tracker.total_usage();
    let _ = rt.agent.usage;
    let (cost, unpriced) = tracker.cost();
    let cost_usd = if unpriced && cost == 0.0 {
        serde_json::Value::Null
    } else {
        serde_json::json!((cost * 1e6).round() / 1e6)
    };
    let wt_report = rt.worktree.as_ref().map(|w| w.finish());
    let (ok, text) = match res {
        Ok(t) => (true, t),
        Err(e) => (false, format!("{e:#}")),
    };
    match fmt {
        OutputFormat::Text => {
            if ok {
                println!("{text}");
            } else {
                eprintln!("error: {text}");
            }
            if let Some(r) = wt_report {
                eprintln!("{r}");
            }
        }
        _ => println!(
            "{}",
            serde_json::json!({"type":"result","is_error":!ok,"result":text,"session_id":session_id,
                "usage":usage,"total_cost_usd":cost_usd,"worktree":wt_report})
        ),
    }
    Ok(if ok { 0 } else { 1 })
}

async fn doctor(cwd: &std::path::Path) -> Result<()> {
    let root = find_project_root(cwd);
    let loaded = config::load(&root, false)?;
    let s = &loaded.settings;
    println!("Venus Code {}", env!("CARGO_PKG_VERSION"));
    println!("project root:   {}", root.display());
    println!("venus home:     {}", config::venus_home().display());
    println!("model:          {}", s.model);
    println!(
        "sandbox:        {:?} (mode {:?}, network {})",
        sandbox::detect(),
        s.sandbox.mode,
        s.sandbox.network
    );
    match sandbox::self_test(cwd, &s.sandbox) {
        Ok(_) => println!("sandbox test:   ✓ commands run inside the sandbox"),
        Err(e) => println!("sandbox test:   ✗ {e}"),
    }
    println!(
        "permission mode:{:?}",
        s.permissions.mode.unwrap_or_default()
    );
    println!(
        "project trusted:{}",
        if loaded.project_settings_hash.is_none() {
            "n/a (no project settings)".to_string()
        } else {
            loaded.project_trusted.to_string()
        }
    );
    println!("providers:");
    for (name, p) in &s.providers {
        let key = match venus_core::credentials::resolve(name, p.api_key_env.as_deref()) {
            Some((k, src)) => format!(
                "✓ {} from {}",
                venus_core::credentials::mask(&k),
                src.label()
            ),
            None if venus_core::providers::key_required(name, p) => {
                format!("✗ no key — venus login {name}")
            }
            None => "no key needed".into(),
        };
        println!(
            "  {name:<11} {:?} {} [{key}]",
            p.kind,
            p.base_url.clone().unwrap_or_default()
        );
    }
    let instr = venus_core::instructions::instruction_files(&root, cwd);
    println!(
        "instruction files: {}",
        if instr.is_empty() {
            "none".into()
        } else {
            instr
                .iter()
                .map(|(p, _)| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    let ext = venus_core::extensions::load(&root);
    println!(
        "skills: {}  commands: {}  agents: {}  plugins: {}",
        ext.skills.len(),
        ext.commands.len(),
        ext.agents.len(),
        ext.plugins.len()
    );
    println!(
        "mcp servers: {}",
        s.mcp_servers.keys().cloned().collect::<Vec<_>>().join(", ")
    );
    println!(
        "ripgrep: {}",
        if std::process::Command::new("rg")
            .arg("--version")
            .output()
            .is_ok()
        {
            "found"
        } else {
            "missing (slower fallback)"
        }
    );
    for w in &loaded.warnings {
        println!("warning: {w}");
    }

    // Network check for the active model's provider.
    let (pname, _) = config::Settings::provider_and_model(&s.model);
    if let Some(p) = s.providers.get(&pname) {
        if let Some(base) = &p.base_url {
            println!("\nnetwork check ({pname}):");
            for var in [
                "HTTPS_PROXY",
                "https_proxy",
                "HTTP_PROXY",
                "ALL_PROXY",
                "NO_PROXY",
            ] {
                if let Ok(v) = std::env::var(var) {
                    println!("  {var}={v}");
                }
            }
            for var in venus_core::net::CA_ENV_VARS {
                if let Ok(v) = std::env::var(var) {
                    println!("  {var}={v}");
                }
            }
            match venus_core::net::probe(base).await {
                Ok(code) => println!("  ✓ reached {base} (HTTP {code})"),
                Err(e) => {
                    println!("  ✗ cannot reach {base}\n    {e}");
                    if let Some(h) = venus_core::net::hint(&e) {
                        println!("    hint: {h}");
                    }
                }
            }
        }
    }
    Ok(())
}

fn trust(cwd: &std::path::Path) -> Result<()> {
    let root = find_project_root(cwd);
    let loaded = config::load(&root, false)?;
    let Some(hash) = loaded.project_settings_hash else {
        println!(
            "No .venus/settings.json in {} — nothing to trust.",
            root.display()
        );
        return Ok(());
    };
    for f in ["settings.json", "settings.local.json"] {
        let p = config::project_config_dir(&root).join(f);
        if let Ok(s) = std::fs::read_to_string(&p) {
            println!("── {} ──\n{s}", p.display());
        }
    }
    println!("\nTrusting allows these settings to run hooks (shell commands), start MCP servers, add allow-rules and providers.");
    print!("Trust this exact content? [y/N] ");
    use std::io::Write;
    std::io::stdout().flush()?;
    let mut a = String::new();
    std::io::stdin().read_line(&mut a)?;
    if a.trim().eq_ignore_ascii_case("y") {
        config::trust::grant(&root, &hash)?;
        println!("Trusted. (Any change to these files will require trusting again.)");
    } else {
        println!("Not trusted.");
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if let Some(msg) = config::migrate_legacy_home() {
        eprintln!("{}{msg}{}", term::DIM, term::RESET);
    }
    let code = match real_main(cli).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}error:{} {e:#}", term::RED, term::RESET);
            1
        }
    };
    std::process::exit(code);
}

async fn real_main(cli: Cli) -> Result<i32> {
    let cwd = match &cli.cwd {
        Some(c) => c.clone(),
        None => std::env::current_dir()?,
    };
    match &cli.cmd {
        Some(Cmd::Sessions) => {
            let pdir = config::project_dir(&find_project_root(&std::fs::canonicalize(&cwd)?));
            for s in SessionStore::list(&pdir) {
                println!("{}  {}  {}", s.id, s.modified, s.preview);
            }
            return Ok(0);
        }
        Some(Cmd::Trust) => {
            trust(&cwd)?;
            return Ok(0);
        }
        Some(Cmd::Doctor) => {
            doctor(&cwd).await?;
            return Ok(0);
        }
        Some(Cmd::Eval {
            suite,
            swebench,
            limit,
            only,
            jobs,
            repeat,
            out,
            keep,
            oracle,
        }) => {
            let opts = eval::Opts {
                oracle: *oracle,
                model: cli.model.clone(),
                jobs: *jobs,
                repeat: *repeat,
                out: out.clone(),
                keep: *keep,
                only: only.clone(),
            };
            return match swebench {
                Some(p) => eval::swebench(p, *limit, opts).await,
                None => eval::run(suite.as_deref().unwrap_or("smoke"), opts).await,
            };
        }
        Some(Cmd::Login { provider }) => return login::login(provider.clone()).await,
        Some(Cmd::Logout { provider }) => return login::logout(provider.clone()),
        Some(Cmd::Auth) => return login::status(),
        Some(Cmd::Setup) => {
            return Ok(if wizard::run().await?.is_some() { 0 } else { 1 });
        }
        Some(Cmd::Update {
            check,
            version,
            force,
        }) => {
            update::run(*check, version.clone(), *force).await?;
            return Ok(0);
        }
        Some(Cmd::Loop {
            every,
            times,
            prompt,
        }) => {
            let mut i = 0u64;
            loop {
                i += 1;
                eprintln!("── loop iteration {i} at {} ──", chrono_now());
                let _ = run_headless(&cli, cwd.clone(), prompt.clone()).await;
                if *times > 0 && i >= *times {
                    return Ok(0);
                }
                tokio::time::sleep(std::time::Duration::from_secs(*every)).await;
            }
        }
        None => {}
    }

    // Piped stdin is appended to the prompt (e.g. `cat error.log | venus -p "explain"`).
    // If a prompt is given, only wait briefly for piped data (stdin may be an idle pipe in CI).
    let mut prompt = cli.prompt.clone().unwrap_or_default();
    if cli.print && !std::io::stdin().is_terminal() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = std::io::stdin().read_to_string(&mut buf);
            let _ = tx.send(buf);
        });
        let buf = if prompt.is_empty() {
            rx.recv().unwrap_or_default()
        } else {
            rx.recv_timeout(std::time::Duration::from_millis(300))
                .unwrap_or_default()
        };
        if !buf.trim().is_empty() {
            prompt = if prompt.is_empty() {
                buf
            } else {
                format!("{prompt}\n\n<stdin>\n{buf}\n</stdin>")
            };
        }
    }
    if cli.print {
        anyhow::ensure!(
            !prompt.trim().is_empty(),
            "-p needs a prompt (argument or stdin)"
        );
        return run_headless(&cli, cwd, prompt).await;
    }
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if tty && wizard::needs_setup(cli.model.as_deref()) {
        wizard::run().await?;
    }
    let full_screen = tty
        && !cli.classic
        && config::env_compat("CLASSIC").is_none()
        && std::env::var("TERM").map(|t| t != "dumb").unwrap_or(true);
    if full_screen {
        tui::run(&cli, cwd, prompt).await
    } else {
        repl::run(&cli, cwd, prompt).await
    }
}

fn chrono_now() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix {t}")
}
