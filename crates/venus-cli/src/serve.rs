//! `venus serve`: the app server every other surface talks to (VS Code, desktop, web, mobile relay).
//!
//! JSON-RPC 2.0 over either
//! * stdio, one JSON message per line — an editor extension spawns `venus serve --stdio`, or
//! * a WebSocket on 127.0.0.1 — clients must present the token from `~/.venus/serve.json`
//!   (`?token=` or the `venus.<token>` subprotocol), and browser origins are refused unless
//!   allowed with `--allow-origin`.
//!
//! The server never prompts on the terminal: approvals, plan reviews and confirmations become
//! requests to the client. See docs/PROTOCOL.md.

use anyhow::{anyhow, bail, Result};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::session::{launch, Flow, Launched, Ui};
use venus_core::security::permissions::PermissionMode;
use venus_core::tools::{Approval, ApprovalRequest, Approver};
use venus_core::types::AgentEvent;

pub const PROTOCOL_VERSION: u32 = 1;

static ANSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07]*\x07").unwrap());

static AUTH_ERR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"no API key for provider '([^']+)'").unwrap());

pub fn strip_ansi(s: &str) -> String {
    ANSI.replace_all(s, "").to_string()
}

/// Outbound messages (responses and notifications) for one connection.
#[derive(Clone)]
struct Out(mpsc::UnboundedSender<Value>);

impl Out {
    fn notify(&self, method: &str, params: Value) {
        let _ = self
            .0
            .send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }
}

/// Requests the server made to the client, waiting for their answers.
#[derive(Clone, Default)]
struct Waiting(Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>);

impl Waiting {
    /// Send `method` with a fresh requestId and wait for `respond`.
    async fn ask(&self, out: &Out, method: &str, mut params: Value) -> Option<Value> {
        let id = format!("r{}", uuid::Uuid::new_v4().simple());
        let (tx, rx) = oneshot::channel();
        self.0.lock().unwrap().insert(id.clone(), tx);
        params["requestId"] = json!(id);
        out.notify(method, params);
        rx.await.ok()
    }
    fn answer(&self, id: &str, v: Value) -> bool {
        match self.0.lock().unwrap().remove(id) {
            Some(tx) => tx.send(v).is_ok(),
            None => false,
        }
    }
    /// Refuse everything still waiting (client gone, session closed).
    fn drain(&self) {
        self.0.lock().unwrap().clear();
    }
}

struct RpcApprover {
    sid: Arc<Mutex<String>>,
    out: Out,
    waiting: Waiting,
}

#[async_trait::async_trait]
impl Approver for RpcApprover {
    async fn approve_tool(
        &self,
        agent: &str,
        tool: &str,
        summary: &str,
        reason: &str,
        rule: &str,
    ) -> Approval {
        self.approve_tool_with_preview(ApprovalRequest {
            agent,
            tool,
            summary,
            reason,
            always_rule: rule,
            preview: None,
            files: &[],
        })
        .await
    }

    async fn approve_tool_with_preview(&self, r: ApprovalRequest<'_>) -> Approval {
        let sid = self.sid.lock().unwrap().clone();
        // Full before/after text lets editors show a real side-by-side diff (skipped for huge files).
        let files: Vec<Value> = r
            .files
            .iter()
            .filter(|f| {
                f.original.as_ref().map(|s| s.len()).unwrap_or(0)
                    + f.proposed.as_ref().map(|s| s.len()).unwrap_or(0)
                    < 2_000_000
            })
            .map(|f| json!({"path": f.path, "original": f.original, "proposed": f.proposed}))
            .collect();
        let v = self
            .waiting
            .ask(
                &self.out,
                "approval/request",
                json!({"sessionId": sid, "agent": r.agent, "tool": r.tool, "summary": r.summary,
                       "reason": r.reason, "rule": r.always_rule, "preview": r.preview, "files": files}),
            )
            .await;
        match v.as_ref().and_then(|v| v["decision"].as_str()) {
            Some("once") => Approval::Once,
            Some("always") => Approval::Always,
            _ => Approval::Deny(
                v.and_then(|v| v["feedback"].as_str().map(String::from))
                    .filter(|f| !f.trim().is_empty()),
            ),
        }
    }

    async fn approve_plan(&self, plan: &str) -> Option<PermissionMode> {
        let sid = self.sid.lock().unwrap().clone();
        let v = self
            .waiting
            .ask(
                &self.out,
                "plan/request",
                json!({"sessionId": sid, "plan": plan}),
            )
            .await?;
        match v["mode"].as_str()? {
            "accept-edits" | "acceptEdits" => Some(PermissionMode::AcceptEdits),
            "default" => Some(PermissionMode::Default),
            _ => None,
        }
    }
}

#[derive(Clone)]
struct RpcUi {
    sid: String,
    out: Out,
    waiting: Waiting,
    focus: Arc<Mutex<String>>,
}

#[async_trait::async_trait]
impl Ui for RpcUi {
    fn print(&self, s: &str) {
        self.out.notify(
            "session/output",
            json!({"sessionId": self.sid, "text": strip_ansi(s), "ansi": s}),
        );
    }
    async fn confirm(&self, question: &str) -> bool {
        self.waiting
            .ask(
                &self.out,
                "confirm/request",
                json!({"sessionId": self.sid, "question": strip_ansi(question)}),
            )
            .await
            .and_then(|v| v["yes"].as_bool())
            .unwrap_or(false)
    }
    fn focus(&self) -> String {
        self.focus.lock().unwrap().clone()
    }
    fn set_focus(&self, agent: &str) {
        *self.focus.lock().unwrap() = agent.to_string();
        self.out.notify(
            "session/focus",
            json!({"sessionId": self.sid, "agent": agent}),
        );
    }
}

struct Live {
    launched: Launched,
    ui: RpcUi,
    cwd: PathBuf,
}

/// One client connection's state.
struct Conn {
    out: Out,
    waiting: Waiting,
    sessions: tokio::sync::Mutex<HashMap<String, Arc<Live>>>,
}

fn err(code: i64, msg: impl Into<String>) -> Value {
    json!({"code": code, "message": msg.into()})
}

fn param<'a>(p: &'a Value, k: &str) -> Result<&'a str> {
    p[k].as_str()
        .ok_or_else(|| anyhow!("missing parameter '{k}'"))
}

impl Conn {
    async fn live(&self, p: &Value) -> Result<Arc<Live>> {
        let sid = param(p, "sessionId")?;
        self.sessions
            .lock()
            .await
            .get(sid)
            .cloned()
            .ok_or_else(|| anyhow!("unknown session '{sid}'"))
    }

    async fn create(&self, p: &Value) -> Result<Value> {
        let cwd = PathBuf::from(param(p, "cwd")?);
        if !cwd.is_dir() {
            bail!("{} is not a directory", cwd.display());
        }
        let cwd = std::fs::canonicalize(&cwd)?;
        let mut args: Vec<String> = vec!["venus".into(), "--no-trust-prompt".into()];
        let flag = |args: &mut Vec<String>, k: &str, v: Option<&str>| {
            if let Some(v) = v {
                args.push(k.into());
                args.push(v.into());
            }
        };
        flag(&mut args, "-m", p["model"].as_str());
        flag(&mut args, "--permission-mode", p["permissionMode"].as_str());
        flag(&mut args, "-r", p["resume"].as_str());
        flag(&mut args, "-w", p["worktree"].as_str());
        if p["continue"].as_bool() == Some(true) {
            args.push("-c".into());
        }
        if p["trustProject"].as_bool() == Some(true) {
            args.push("--trust-project".into());
        }
        let cli =
            <crate::Cli as clap::Parser>::try_parse_from(&args).map_err(|e| anyhow!("{e}"))?;

        let root = venus_core::config::find_project_root(&cwd);
        let loaded = venus_core::config::load(&root, cli.trust_project)?;
        let untrusted = loaded.project_settings_hash.is_some() && !loaded.project_trusted;

        let sid_cell = Arc::new(Mutex::new(String::new()));
        let approver = Arc::new(RpcApprover {
            sid: sid_cell.clone(),
            out: self.out.clone(),
            waiting: self.waiting.clone(),
        });
        // Events can start before we know the id (the session file is created in launch), so
        // they carry it from the shared cell.
        let (out, cell) = (self.out.clone(), sid_cell.clone());
        let sink: venus_core::tools::EventSink = Arc::new(move |e: AgentEvent| {
            if let AgentEvent::SessionStart { session_id, .. } = &e {
                let mut c = cell.lock().unwrap();
                if c.is_empty() {
                    *c = session_id.clone();
                }
            }
            let sid = cell.lock().unwrap().clone();
            out.notify("session/event", json!({"sessionId": sid, "event": e}));
        });
        let launched = launch(&cli, cwd.clone(), approver, sink, "").await?;
        let sid = launched.session_id();
        let sid = if sid.is_empty() {
            format!("ephemeral-{}", uuid::Uuid::new_v4().simple())
        } else {
            sid
        };
        *sid_cell.lock().unwrap() = sid.clone();
        let ui = RpcUi {
            sid: sid.clone(),
            out: self.out.clone(),
            waiting: self.waiting.clone(),
            focus: Arc::new(Mutex::new("main".into())),
        };
        let b = &launched.banner;
        let resp = json!({
            "sessionId": sid,
            "model": b.model,
            "permissionMode": b.mode,
            "sandbox": b.sandbox,
            "cwd": cwd,
            "resumedMessages": b.resumed,
            "warnings": launched.warnings,
            "projectSettingsUntrusted": untrusted,
        });
        self.sessions
            .lock()
            .await
            .insert(sid, Arc::new(Live { launched, ui, cwd }));
        Ok(resp)
    }

    async fn handle(&self, method: &str, p: Value) -> Result<Value> {
        match method {
            "initialize" => Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "serverInfo": {"name": "venus-code", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"streaming": true, "approvals": true, "plans": true, "teams": true, "commands": true}
            })),
            "session/create" => self.create(&p).await,
            "auth/status" => {
                let s = crate::login::user_settings();
                let (active, _) = venus_core::config::Settings::provider_and_model(&s.model);
                let providers: Vec<Value> = s
                    .providers
                    .iter()
                    .filter(|(_, c)| c.kind != venus_core::config::ProviderKind::Mock)
                    .map(|(n, c)| {
                        let src = venus_core::credentials::resolve(n, c.api_key_env.as_deref());
                        json!({"name": n, "needsKey": venus_core::providers::key_required(n, c),
                               "hasKey": src.is_some(), "source": src.map(|(_, s)| s.label()),
                               "keyUrl": crate::login::key_url(n)})
                    })
                    .collect();
                Ok(json!({"model": s.model, "provider": active, "providers": providers}))
            }
            "auth/login" => {
                let provider = param(&p, "provider")?;
                let key = param(&p, "key")?.trim().to_string();
                if key.is_empty() || key.chars().any(|c| c.is_whitespace()) {
                    bail!("that doesn't look like an API key");
                }
                let s = crate::login::user_settings();
                let cfg = s
                    .providers
                    .get(provider)
                    .ok_or_else(|| anyhow!("unknown provider '{provider}'"))?;
                let verified = match crate::login::verify(cfg, &key).await {
                    crate::login::Check::Valid => true,
                    crate::login::Check::Invalid(m) => bail!("{m}"),
                    crate::login::Check::Unknown(_) => false,
                };
                let src = venus_core::credentials::save(provider, &key)?;
                if let Some(m) = p["model"].as_str() {
                    crate::wizard::save_model(m)?;
                }
                Ok(json!({"saved": true, "verified": verified, "storedIn": src.label()}))
            }
            "models/list" => {
                let s = crate::login::user_settings();
                let list: Vec<Value> = ["anthropic", "openai", "openrouter"]
                    .iter()
                    .flat_map(|p| {
                        crate::wizard::models_for(p)
                            .into_iter()
                            .map(move |(m, d)| json!({"id": format!("{p}/{m}"), "label": d}))
                    })
                    .collect();
                Ok(json!({"current": s.model, "suggested": list}))
            }
            "commands/list" => {
                let mut v: Vec<Value> = crate::session::COMMANDS
                    .iter()
                    .map(|(n, a, d)| json!({"name": n, "args": a, "description": d}))
                    .collect();
                if let Some(cwd) = p["cwd"].as_str() {
                    let root = venus_core::config::find_project_root(std::path::Path::new(cwd));
                    for c in venus_core::extensions::load(&root).commands {
                        v.push(json!({"name": c.name, "args": "", "description": c.description, "custom": true}));
                    }
                }
                Ok(json!({"commands": v}))
            }
            "session/list" => {
                let cwd = std::fs::canonicalize(param(&p, "cwd")?)?;
                let pdir =
                    venus_core::config::project_dir(&venus_core::config::find_project_root(&cwd));
                let v: Vec<Value> = venus_core::session::SessionStore::list(&pdir)
                    .into_iter()
                    .map(|s| json!({"sessionId": s.id, "modified": s.modified, "preview": s.preview}))
                    .collect();
                Ok(json!({"sessions": v}))
            }
            "session/send" => {
                let live = self.live(&p).await?;
                let text = param(&p, "text")?.to_string();
                if let Some(a) = p["agent"].as_str() {
                    live.ui.set_focus(a);
                }
                // Slash commands may take a while (/compact, /review…): run them in the background
                // so this connection keeps serving; their output arrives as session/output.
                let ui = live.ui.clone();
                let session = live.launched.session.clone();
                let out = self.out.clone();
                let sid = ui.sid.clone();
                tokio::spawn(async move {
                    match session.submit(&ui as &dyn Ui, &text).await {
                        Ok(Flow::Exit) => {
                            out.notify("session/exitRequested", json!({"sessionId": sid}))
                        }
                        Ok(Flow::Continue) => {}
                        Err(e) => ui.print(&format!("error: {e:#}")),
                    }
                });
                Ok(json!({"accepted": true}))
            }
            "session/interrupt" => {
                let live = self.live(&p).await?;
                let agent = p["agent"]
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| live.ui.focus());
                Ok(json!({"interrupted": live.launched.session.interrupt(&agent)}))
            }
            "session/setMode" => {
                let live = self.live(&p).await?;
                let m = param(&p, "mode")?;
                let mode: PermissionMode = m.parse().map_err(|_| anyhow!("unknown mode '{m}'"))?;
                live.launched.session.ctx.perms.set_mode(mode);
                Ok(json!({"permissionMode": m}))
            }
            "session/setReasoning" => {
                // { effort?: level | "default", thinking?: "auto"|"on"|"off", show?: bool }
                let live = self.live(&p).await?;
                let s = &live.launched.session;
                let mut a = s
                    .agent
                    .try_lock()
                    .map_err(|_| anyhow!("the agent is busy; change reasoning when it is idle"))?;
                let mut r = a.reasoning.clone();
                if let Some(e) = p.get("effort").filter(|v| !v.is_null()) {
                    let e = e
                        .as_str()
                        .ok_or_else(|| anyhow!("effort must be a string"))?;
                    r.effort = if matches!(e, "default" | "auto" | "") {
                        None
                    } else {
                        Some(e.parse().map_err(|x: String| anyhow!(x))?)
                    };
                }
                if let Some(t) = p.get("thinking").and_then(|v| v.as_str()) {
                    r.thinking = t.parse().map_err(|x: String| anyhow!(x))?;
                }
                if let Some(v) = p.get("show").and_then(|v| v.as_bool()) {
                    r.show = v;
                }
                a.reasoning = r.clone();
                *s.reasoning.lock().unwrap() = r.clone();
                Ok(reasoning_json(&r))
            }
            "session/status" => {
                let live = self.live(&p).await?;
                let s = &live.launched.session;
                let tr = &s.tracker;
                let (cost, unpriced) = tr.cost();
                let threads: Vec<Value> = tr
                    .threads()
                    .into_iter()
                    .map(|(n, t)| json!({"agent": n, "kind": t.kind, "status": t.status, "activity": t.activity, "tokens": t.tokens, "costUsd": t.cost, "model": t.model}))
                    .collect();
                Ok(json!({
                    "costUsd": cost, "costIsLowerBound": unpriced,
                    "usage": tr.total_usage(),
                    "contextFraction": tr.context_fraction(&live.ui.focus(), live.launched.context_window),
                    "permissionMode": format!("{:?}", s.mode()),
                    "reasoning": reasoning_json(&s.reasoning.lock().unwrap()),
                    "focus": live.ui.focus(),
                    "agents": threads,
                    "cwd": live.cwd,
                }))
            }
            "session/history" => {
                let live = self.live(&p).await?;
                let a = live.launched.session.agent.lock().await;
                let msgs: Vec<Value> = a
                    .messages
                    .iter()
                    .map(|m| {
                        let blocks: Vec<Value> = m
                            .content
                            .iter()
                            .map(|b| match b {
                                venus_core::types::ContentBlock::Text { text } => json!({"type": "text", "text": text}),
                                venus_core::types::ContentBlock::ToolUse { id, name, input } => json!({"type": "tool_use", "id": id, "name": name, "input": input}),
                                venus_core::types::ContentBlock::ToolResult { tool_use_id, content, is_error, .. } => json!({"type": "tool_result", "toolUseId": tool_use_id, "content": crate::serve::clip(content, 4000), "isError": is_error}),
                                venus_core::types::ContentBlock::Image { .. } => json!({"type": "image"}),
                                venus_core::types::ContentBlock::Thinking { text, .. } => json!({"type": "thinking", "text": text}),
                            })
                            .collect();
                        json!({"role": format!("{:?}", m.role).to_lowercase(), "content": blocks})
                    })
                    .collect();
                Ok(json!({"messages": msgs}))
            }
            "session/close" => {
                let sid = param(&p, "sessionId")?.to_string();
                let live = self.sessions.lock().await.remove(&sid);
                match live.and_then(|l| Arc::try_unwrap(l).ok()) {
                    Some(l) => {
                        let report = l.launched.shutdown().await;
                        Ok(json!({"closed": true, "worktree": report}))
                    }
                    None => bail!("unknown or busy session '{sid}'"),
                }
            }
            "approval/respond" | "plan/respond" | "confirm/respond" => {
                let id = param(&p, "requestId")?;
                if self.waiting.answer(id, p.clone()) {
                    Ok(json!({"ok": true}))
                } else {
                    bail!("no pending request '{id}' (already answered or expired)")
                }
            }
            "shutdown" => Ok(json!({})),
            _ => Err(anyhow!("method not found: {method}")),
        }
    }

    async fn close_all(&self) {
        self.waiting.drain();
        let all: Vec<Arc<Live>> = self.sessions.lock().await.drain().map(|(_, v)| v).collect();
        for l in all {
            if let Ok(l) = Arc::try_unwrap(l) {
                l.launched.shutdown().await;
            }
        }
    }
}

pub fn clip(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut e = n;
    while !s.is_char_boundary(e) {
        e -= 1;
    }
    format!("{}…", &s[..e])
}

/// Serve one connection: `incoming` yields raw messages, replies go to the returned receiver.
async fn serve_conn(
    mut incoming: mpsc::UnboundedReceiver<String>,
    out_tx: mpsc::UnboundedSender<Value>,
) {
    let conn = Arc::new(Conn {
        out: Out(out_tx.clone()),
        waiting: Waiting::default(),
        sessions: tokio::sync::Mutex::default(),
    });
    while let Some(raw) = incoming.recv().await {
        let msg: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                let _ = out_tx.send(json!({"jsonrpc": "2.0", "id": null, "error": err(-32700, format!("parse error: {e}"))}));
                continue;
            }
        };
        let id = msg.get("id").cloned();
        let method = msg["method"].as_str().unwrap_or("").to_string();
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        if method == "shutdown" || method == "exit" {
            if let Some(id) = id {
                let _ = out_tx.send(json!({"jsonrpc": "2.0", "id": id, "result": {}}));
            }
            break;
        }
        let (conn, tx) = (conn.clone(), out_tx.clone());
        // Each request runs on its own task: a slow session/create must not hold up an approval answer.
        tokio::spawn(async move {
            let r = conn.handle(&method, params).await;
            if let Some(id) = id {
                let m = match r {
                    Ok(v) => json!({"jsonrpc": "2.0", "id": id, "result": v}),
                    Err(e) => {
                        let msg = format!("{e:#}");
                        let code = if msg.starts_with("method not found") {
                            -32601
                        } else {
                            -32000
                        };
                        let mut er = err(code, msg.clone());
                        // Let clients offer sign-in instead of showing a raw error.
                        if let Some(c) = AUTH_ERR.captures(&msg) {
                            er["data"] = json!({"kind": "auth", "provider": &c[1]});
                        }
                        json!({"jsonrpc": "2.0", "id": id, "error": er})
                    }
                };
                let _ = tx.send(m);
            }
        });
    }
    conn.close_all().await;
}

pub async fn run_stdio() -> Result<i32> {
    let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(v) = out_rx.recv().await {
            let mut line = serde_json::to_vec(&v).unwrap_or_default();
            line.push(b'\n');
            if stdout.write_all(&line).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if !l.trim().is_empty() && in_tx.send(l).is_err() {
                break;
            }
        }
    });
    serve_conn(in_rx, out_tx).await;
    writer.abort();
    Ok(0)
}

fn serve_info_path() -> PathBuf {
    venus_core::config::venus_home().join("serve.json")
}

fn write_private(path: &std::path::Path, content: &str) -> Result<()> {
    use std::io::Write;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("tmp");
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(&tmp)?;
    f.write_all(content.as_bytes())?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Constant-time comparison for the connection token.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

pub async fn run_ws(port: u16, allow_origins: Vec<String>) -> Result<i32> {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use tokio_tungstenite::tungstenite::Message;

    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let addr = listener.local_addr()?;
    write_private(
        &serve_info_path(),
        &serde_json::to_string_pretty(
            &json!({"url": format!("ws://{addr}"), "port": addr.port(), "token": token, "pid": std::process::id(), "protocolVersion": PROTOCOL_VERSION}),
        )?,
    )?;
    eprintln!(
        "venus serve listening on ws://{addr}\nconnection token: {}  (also in {})",
        token,
        serve_info_path().display()
    );
    let token = Arc::new(token);
    let allow = Arc::new(allow_origins);
    loop {
        let (stream, peer) = listener.accept().await?;
        let (token, allow) = (token.clone(), allow.clone());
        tokio::spawn(async move {
            let mut chosen_proto: Option<String> = None;
            let cb = |req: &Request,
                      mut resp: Response|
             -> std::result::Result<Response, ErrorResponse> {
                let deny = |code: u16, why: &str| {
                    let mut r = ErrorResponse::new(Some(why.to_string()));
                    *r.status_mut() =
                        tokio_tungstenite::tungstenite::http::StatusCode::from_u16(code).unwrap();
                    r
                };
                // Web pages can open WebSockets to localhost; only allow listed origins.
                if let Some(o) = req.headers().get("origin").and_then(|v| v.to_str().ok()) {
                    if !allow.iter().any(|a| a == o) {
                        return Err(deny(403, "origin not allowed"));
                    }
                }
                let from_query = req.uri().query().and_then(|q| {
                    q.split('&')
                        .find_map(|kv| kv.strip_prefix("token=").map(String::from))
                });
                let from_proto = req
                    .headers()
                    .get("sec-websocket-protocol")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| {
                        v.split(',')
                            .map(str::trim)
                            .find_map(|p| p.strip_prefix("venus.").map(String::from))
                    });
                let ok = from_query
                    .as_deref()
                    .map(|t| same(t, &token))
                    .unwrap_or(false)
                    || from_proto
                        .as_deref()
                        .map(|t| same(t, &token))
                        .unwrap_or(false);
                if !ok {
                    return Err(deny(401, "missing or wrong token"));
                }
                if let Some(t) = from_proto {
                    let p = format!("venus.{t}");
                    resp.headers_mut()
                        .insert("sec-websocket-protocol", p.parse().unwrap());
                    chosen_proto = Some(p);
                }
                Ok(resp)
            };
            let ws = match tokio_tungstenite::accept_hdr_async(stream, cb).await {
                Ok(ws) => ws,
                Err(e) => {
                    eprintln!("refused connection from {peer}: {e}");
                    return;
                }
            };
            let _ = chosen_proto;
            let (mut sink, mut source) = ws.split();
            let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();
            let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
            let writer = tokio::spawn(async move {
                while let Some(v) = out_rx.recv().await {
                    if sink.send(Message::text(v.to_string())).await.is_err() {
                        break;
                    }
                }
            });
            tokio::spawn(async move {
                while let Some(Ok(m)) = source.next().await {
                    match m {
                        Message::Text(t) => {
                            if in_tx.send(t.to_string()).is_err() {
                                break;
                            }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
            });
            serve_conn(in_rx, out_tx).await;
            writer.abort();
        });
    }
}

fn reasoning_json(r: &venus_core::reasoning::ReasoningSettings) -> Value {
    json!({
        "effort": r.effort.map(|e| e.as_str()),
        "thinking": r.thinking.to_string(),
        "show": r.show,
        "label": r.label(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_is_stripped_and_tokens_compare() {
        assert_eq!(strip_ansi("\x1b[1;32mok\x1b[0m"), "ok");
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "ab"));
    }
}
