//! Terminal layer for concurrent agents.
//!
//! * One line-editor thread owns stdin; the prompt stays live while agents work.
//! * Output from agents is printed *above* the prompt via rustyline's external printer.
//! * Permission requests are queued and answered at the prompt (y / a / n [reason]), so any
//!   agent — main or teammate — can ask while you keep typing.
//! * A focus: the focused agent's events render in full; other agents render as compact lines.
//!   Every agent's full log is kept so `/agent <name>` can replay it.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, oneshot};
use vector_core::security::permissions::PermissionMode;
use vector_core::tools::{Approval, Approver};
use vector_core::types::AgentEvent;

pub const DIM: &str = "\x1b[2m";
pub const BOLD: &str = "\x1b[1m";
pub const RED: &str = "\x1b[31m";
pub const GREEN: &str = "\x1b[32m";
pub const YELLOW: &str = "\x1b[33m";
pub const MAGENTA: &str = "\x1b[35m";
pub const CYAN: &str = "\x1b[36m";
pub const RESET: &str = "\x1b[0m";

pub enum Input {
    Line(String),
    Interrupt,
    Eof,
}

struct ReadReq {
    prompt: String,
    reply: oneshot::Sender<Input>,
}

enum Answer {
    Tool(Approval),
    Plan(Option<PermissionMode>),
}

struct Pending {
    agent: String,
    summary: String,
    is_plan: bool,
    tx: oneshot::Sender<Answer>,
}

#[derive(Clone, Default)]
pub struct ThreadInfo {
    pub kind: String,
    pub status: String,
    pub activity: String,
    pub tokens: u64,
}

type Printer = Box<dyn rustyline::ExternalPrinter + Send>;

#[derive(Clone)]
pub struct Term {
    tx: mpsc::UnboundedSender<ReadReq>,
    printer: Arc<Mutex<Option<Printer>>>,
    pending: Arc<Mutex<VecDeque<Pending>>>,
    pub focus: Arc<Mutex<String>>,
    logs: Arc<Mutex<HashMap<String, VecDeque<String>>>>,
    pub threads: Arc<Mutex<BTreeMap<String, ThreadInfo>>>,
    pub verbose: bool,
}

impl Term {
    pub fn start(verbose: bool) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<ReadReq>();
        let (ptx, prx) = std::sync::mpsc::channel::<Option<Printer>>();
        std::thread::spawn(move || {
            let mut ed = rustyline::DefaultEditor::new().expect("terminal");
            let p: Option<Printer> = ed
                .create_external_printer()
                .ok()
                .map(|p| Box::new(p) as Printer);
            let _ = ptx.send(p);
            let hist = vector_core::config::vector_home().join("history.txt");
            let _ = ed.load_history(&hist);
            while let Some(req) = rx.blocking_recv() {
                let res = match ed.readline(&req.prompt) {
                    Ok(l) => {
                        if !l.trim().is_empty() && l.trim().len() > 1 {
                            let _ = ed.add_history_entry(l.as_str());
                            let _ = ed.save_history(&hist);
                        }
                        Input::Line(l)
                    }
                    Err(rustyline::error::ReadlineError::Interrupted) => Input::Interrupt,
                    Err(_) => Input::Eof,
                };
                let _ = req.reply.send(res);
            }
        });
        let printer = prx.recv().ok().flatten();
        Self {
            tx,
            printer: Arc::new(Mutex::new(printer)),
            pending: Arc::default(),
            focus: Arc::new(Mutex::new("main".into())),
            logs: Arc::default(),
            threads: Arc::default(),
            verbose,
        }
    }

    pub async fn read_line(&self, prompt: &str) -> Input {
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(ReadReq {
                prompt: prompt.into(),
                reply,
            })
            .is_err()
        {
            return Input::Eof;
        }
        rx.await.unwrap_or(Input::Eof)
    }

    /// Print above the live prompt (safe from any task/thread).
    pub fn print(&self, s: &str) {
        let mut p = self.printer.lock().unwrap();
        match p.as_mut() {
            Some(pr) => {
                let _ = pr.print(format!("{s}\n"));
            }
            None => println!("{s}"),
        }
    }

    pub fn focus(&self) -> String {
        self.focus.lock().unwrap().clone()
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap().len()
    }

    /// If approvals are waiting and the line is an answer (y / a / n [reason]), resolve the oldest.
    pub fn answer(&self, line: &str) -> bool {
        let l = line.trim();
        let lower = l.to_lowercase();
        let (word, rest) = match lower.split_once(char::is_whitespace) {
            Some((w, _)) => (w.to_string(), l[w.len()..].trim().to_string()),
            None => (lower.clone(), String::new()),
        };
        if !["y", "yes", "a", "always", "n", "no"].contains(&word.as_str()) {
            return false;
        }
        let Some(p) = self.pending.lock().unwrap().pop_front() else {
            return false;
        };
        let ans = if p.is_plan {
            Answer::Plan(match word.as_str() {
                "a" | "always" => Some(PermissionMode::AcceptEdits),
                "y" | "yes" => Some(PermissionMode::Default),
                _ => None,
            })
        } else {
            Answer::Tool(match word.as_str() {
                "y" | "yes" => Approval::Once,
                "a" | "always" => Approval::Always,
                _ => Approval::Deny(if rest.is_empty() { None } else { Some(rest) }),
            })
        };
        let verdict = match &ans {
            Answer::Tool(Approval::Deny(_)) | Answer::Plan(None) => format!("{RED}denied{RESET}"),
            _ => format!("{GREEN}approved{RESET}"),
        };
        let _ = p.tx.send(ans);
        self.print(&format!("  {DIM}{} → {}: {verdict}", p.agent, p.summary));
        if let Some(next) = self.pending.lock().unwrap().front() {
            self.print(&format!(
                "{YELLOW}? next approval: [{}] {}  (y / a / n){RESET}",
                next.agent, next.summary
            ));
        }
        true
    }

    fn log(&self, agent: &str, line: String) {
        let mut logs = self.logs.lock().unwrap();
        let q = logs.entry(agent.to_string()).or_default();
        q.push_back(line);
        while q.len() > 400 {
            q.pop_front();
        }
    }

    pub fn history(&self, agent: &str, n: usize) -> Vec<String> {
        let logs = self.logs.lock().unwrap();
        logs.get(agent)
            .map(|q| q.iter().skip(q.len().saturating_sub(n)).cloned().collect())
            .unwrap_or_default()
    }
}

fn first_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let mut out: Vec<String> = lines
        .iter()
        .take(n)
        .map(|l| l.chars().take(160).collect())
        .collect();
    if lines.len() > n {
        out.push(format!("… +{} lines", lines.len() - n));
    }
    out.join("\n     ")
}

fn short_input(name: &str, input: &serde_json::Value) -> String {
    let pick = |k: &str| input.get(k).and_then(|v| v.as_str()).map(|s| s.to_string());
    let s = match name {
        "Bash" => pick("command"),
        "Read" | "Write" | "Edit" => pick("file_path"),
        "Glob" | "Grep" => pick("pattern"),
        "WebFetch" => pick("url"),
        "Task" => pick("description"),
        "Skill" => pick("name"),
        "SpawnTeammate" | "StopTeammate" => pick("name"),
        "SendMessage" => pick("to").map(|t| format!("→ {t}")),
        "TeamTaskCreate" => pick("title"),
        "TeamTaskClaim" | "TeamTaskUpdate" => input.get("id").map(|i| {
            format!(
                "#{i}{}",
                pick("status")
                    .map(|s| format!(" → {s}"))
                    .unwrap_or_default()
            )
        }),
        _ => None,
    }
    .unwrap_or_else(|| input.to_string());
    s.chars().take(120).collect()
}

/// Stable per-agent colour for tags.
fn agent_color(name: &str) -> String {
    if name == "main" {
        return String::new();
    }
    let palette = [
        (56, 189, 248),
        (167, 139, 250),
        (244, 114, 182),
        (52, 211, 153),
        (251, 191, 36),
        (129, 140, 248),
        (45, 212, 191),
    ];
    let h = name
        .bytes()
        .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    crate::banner::fg(
        palette[h as usize % palette.len()],
        crate::banner::color_mode(),
    )
}

fn tag(agent: &str) -> String {
    if agent == "user" {
        format!("{BOLD}you{RESET} ")
    } else if agent == "main" {
        String::new()
    } else {
        format!("{}{BOLD}[{agent}]{RESET} ", agent_color(agent))
    }
}

/// Full rendering of an event (used for the focused agent and for the replay log).
fn full(e: &AgentEvent, verbose: bool) -> Option<(String, String)> {
    let mode = crate::banner::color_mode();
    match e {
        AgentEvent::AssistantText { agent, text } => {
            Some((agent.clone(), format!("{}{}\n", tag(agent), text.trim())))
        }
        AgentEvent::ToolStart {
            agent, name, input, ..
        } => {
            if name == "TodoWrite" {
                let items = input["todos"].as_array().cloned().unwrap_or_default();
                let mut s = format!("{}{CYAN}⏺ Todos{RESET}", tag(agent));
                for i in items {
                    let (m, c) = match i["status"].as_str() {
                        Some("completed") => ("☒", DIM),
                        Some("in_progress") => ("◐", BOLD),
                        _ => ("☐", ""),
                    };
                    s += &format!("\n  {c}{m} {}{RESET}", i["content"].as_str().unwrap_or(""));
                }
                Some((agent.clone(), s))
            } else {
                let dot = crate::banner::fg((34, 211, 238), mode);
                Some((
                    agent.clone(),
                    format!(
                        "{}{dot}⏺{RESET} {BOLD}{name}{RESET}({})",
                        tag(agent),
                        short_input(name, input)
                    ),
                ))
            }
        }
        AgentEvent::ToolEnd {
            agent,
            name,
            output,
            is_error,
            ..
        } => {
            if name == "TodoWrite" {
                return None;
            }
            let n = if verbose {
                200
            } else if *is_error {
                8
            } else {
                3
            };
            let color = if *is_error { RED } else { DIM };
            Some((
                agent.clone(),
                format!("  {color}⎿  {}{RESET}", first_lines(output, n)),
            ))
        }
        AgentEvent::PermissionDenied {
            agent,
            tool,
            reason,
        } => Some((
            agent.clone(),
            format!("  {}{RED}✗ {tool}: {reason}{RESET}", tag(agent)),
        )),
        _ => None,
    }
}

pub fn render_event(term: &Term, e: &AgentEvent) {
    // Track threads for /agent.
    {
        let mut th = term.threads.lock().unwrap();
        match e {
            AgentEvent::AgentStatus {
                agent,
                status,
                detail,
            } => {
                let t = th.entry(agent.clone()).or_default();
                t.kind = if agent == "main" {
                    "lead".into()
                } else {
                    "teammate".into()
                };
                t.status = status.clone();
                t.activity = detail.clone();
            }
            AgentEvent::ToolStart {
                agent, name, input, ..
            } => {
                let t = th.entry(agent.clone()).or_insert_with(|| ThreadInfo {
                    kind: "subagent".into(),
                    status: "running".into(),
                    ..Default::default()
                });
                t.activity = format!(
                    "{name}({})",
                    short_input(name, input)
                        .chars()
                        .take(50)
                        .collect::<String>()
                );
            }
            AgentEvent::Usage { agent, usage } => {
                th.entry(agent.clone())
                    .or_insert_with(|| ThreadInfo {
                        kind: "subagent".into(),
                        status: "running".into(),
                        ..Default::default()
                    })
                    .tokens += usage.input_tokens + usage.output_tokens;
            }
            AgentEvent::Done { agent, .. } => {
                if let Some(t) = th.get_mut(agent) {
                    if t.kind == "subagent" {
                        t.status = "done".into();
                    }
                }
            }
            _ => {}
        }
    }

    let focus = term.focus();
    if let Some((agent, line)) = full(e, term.verbose) {
        term.log(&agent, line.clone());
        if agent == focus || (focus == "main" && agent.contains(':')) {
            // focused agent (subagents of main are shown inline with main, as before)
            term.print(&line);
        } else {
            // compact one-liners for everyone else
            let compact = match e {
                AgentEvent::ToolStart { name, input, .. } if name != "TodoWrite" => Some(format!(
                    "{}{DIM}⏺ {name}({}){RESET}",
                    tag(&agent),
                    short_input(name, input)
                        .chars()
                        .take(70)
                        .collect::<String>()
                )),
                AgentEvent::AssistantText { text, .. } => Some(format!(
                    "{}{DIM}{}{RESET}",
                    tag(&agent),
                    text.lines()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("")
                        .chars()
                        .take(110)
                        .collect::<String>()
                )),
                AgentEvent::ToolEnd {
                    name,
                    is_error: true,
                    ..
                } => Some(format!("{}{RED}✗ {name} failed{RESET}", tag(&agent))),
                AgentEvent::PermissionDenied { .. } => Some(line.clone()),
                _ => None,
            };
            if let Some(c) = compact {
                term.print(&c);
            }
        }
        return;
    }

    match e {
        AgentEvent::TeamMessage { from, to, text } => {
            let line = if to == "user" || from == "user" {
                format!(
                    "{MAGENTA}✉{RESET} {}{RESET} → {}{RESET}\n{}",
                    if from == "main" {
                        "main".to_string()
                    } else {
                        tag(from).trim_end().to_string()
                    },
                    if to == "user" {
                        "you".to_string()
                    } else {
                        to.clone()
                    },
                    text.trim()
                )
            } else {
                format!(
                    "{MAGENTA}✉{RESET} {}→ {} {DIM}{}{RESET}",
                    tag(from),
                    to,
                    first_lines(text, 2)
                )
            };
            term.log(from, line.clone());
            if to != "all" {
                term.log(to, line.clone());
            }
            if from != "user" {
                term.print(&line);
            }
        }
        AgentEvent::TaskUpdated { task } => {
            let st = task["status"].as_str().unwrap_or("");
            let icon = match st {
                "done" => format!("{GREEN}✔{RESET}"),
                "blocked" => format!("{RED}⊘{RESET}"),
                "in_progress" => format!("{CYAN}◐{RESET}"),
                _ => "☐".into(),
            };
            term.print(&format!(
                "{icon} {DIM}task #{} [{st}] {}{}{RESET}",
                task["id"],
                task["title"].as_str().unwrap_or(""),
                task["owner"]
                    .as_str()
                    .map(|o| format!(" · {o}"))
                    .unwrap_or_default()
            ));
        }
        AgentEvent::AgentStatus { agent, status, .. } => {
            if agent == "main" {
                if status == "running" {
                    term.print(&format!(
                        "{}",
                        crate::banner::gradient(
                            "✦ working…",
                            0.0,
                            0.6,
                            crate::banner::color_mode()
                        )
                    ));
                }
            } else {
                let s = match status.as_str() {
                    "running" => format!("{GREEN}running{RESET}"),
                    "idle" => format!("{DIM}idle{RESET}"),
                    _ => format!("{DIM}{status}{RESET}"),
                };
                term.print(&format!("{}{DIM}◆{RESET} {s}", tag(agent)));
            }
        }
        AgentEvent::Notice { message } => term.print(&format!("{YELLOW}! {message}{RESET}")),
        AgentEvent::Compacted {
            before_tokens,
            after_tokens,
        } => term.print(&format!(
            "{DIM}⟳ context compacted: ~{before_tokens} → ~{after_tokens} tokens{RESET}"
        )),
        _ => {}
    }
}

pub struct TermApprover {
    pub term: Term,
}

#[async_trait::async_trait]
impl Approver for TermApprover {
    async fn approve_tool(
        &self,
        agent: &str,
        tool: &str,
        summary: &str,
        reason: &str,
        always_rule: &str,
    ) -> Approval {
        let (tx, rx) = oneshot::channel();
        let short = format!("{tool}: {}", summary.chars().take(100).collect::<String>());
        let queued = {
            let mut p = self.term.pending.lock().unwrap();
            p.push_back(Pending {
                agent: agent.into(),
                summary: short.clone(),
                is_plan: false,
                tx,
            });
            p.len()
        };
        let who = if agent == "main" {
            String::new()
        } else {
            format!(" {}", tag(agent).trim_end())
        };
        self.term.print(&format!(
            "\n{YELLOW}┌ Permission required{RESET}{who}{}\n{YELLOW}│{RESET} {BOLD}{tool}{RESET}: {summary}\n{YELLOW}│{RESET} {DIM}{reason}{RESET}\n{YELLOW}└{RESET} type {BOLD}y{RESET} allow once · {BOLD}a{RESET} allow {BOLD}{always_rule}{RESET} this session · {BOLD}n{RESET} [what to do instead]",
            if queued > 1 { format!(" {DIM}({queued} waiting){RESET}") } else { String::new() }
        ));
        match rx.await {
            Ok(Answer::Tool(a)) => a,
            _ => Approval::Deny(None),
        }
    }

    async fn approve_plan(&self, plan: &str) -> Option<PermissionMode> {
        let (tx, rx) = oneshot::channel();
        self.term.pending.lock().unwrap().push_back(Pending {
            agent: "main".into(),
            summary: "plan".into(),
            is_plan: true,
            tx,
        });
        self.term.print(&format!(
            "\n{CYAN}━━━━━━━━ Proposed plan ━━━━━━━━{RESET}\n{}\n{CYAN}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━{RESET}\ntype {BOLD}a{RESET} approve + auto-accept edits · {BOLD}y{RESET} approve, ask before edits · {BOLD}n{RESET} keep planning",
            plan.trim()
        ));
        match rx.await {
            Ok(Answer::Plan(m)) => m,
            _ => None,
        }
    }
}
