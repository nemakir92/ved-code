//! Terminal I/O: a single line-editor thread (so REPL input and permission prompts never fight
//! over stdin), event rendering, a spinner, and the interactive Approver.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot};
use vector_core::security::permissions::PermissionMode;
use vector_core::tools::{Approval, Approver};
use vector_core::types::AgentEvent;

pub const DIM: &str = "\x1b[2m";
pub const BOLD: &str = "\x1b[1m";
pub const RED: &str = "\x1b[31m";
pub const GREEN: &str = "\x1b[32m";
pub const YELLOW: &str = "\x1b[33m";
pub const BLUE: &str = "\x1b[34m";
pub const MAGENTA: &str = "\x1b[35m";
pub const CYAN: &str = "\x1b[36m";
pub const RESET: &str = "\x1b[0m";

pub struct ReadReq {
    pub prompt: String,
    pub reply: oneshot::Sender<Option<String>>,
}

#[derive(Clone)]
pub struct Term {
    tx: mpsc::UnboundedSender<ReadReq>,
    pub out: Arc<Mutex<()>>,
    pub busy: Arc<AtomicBool>,
    busy_since: Arc<AtomicU64>,
    start: Instant,
}

impl Term {
    pub fn start() -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<ReadReq>();
        std::thread::spawn(move || {
            let mut ed = rustyline::DefaultEditor::new().expect("terminal");
            let hist = vector_core::config::vector_home().join("history.txt");
            let _ = ed.load_history(&hist);
            while let Some(req) = rx.blocking_recv() {
                let line = match ed.readline(&req.prompt) {
                    Ok(l) => {
                        if !l.trim().is_empty() && req.prompt.contains('›') {
                            let _ = ed.add_history_entry(l.as_str());
                            let _ = ed.save_history(&hist);
                        }
                        Some(l)
                    }
                    Err(rustyline::error::ReadlineError::Interrupted) => Some(String::new()),
                    Err(_) => None,
                };
                let _ = req.reply.send(line);
            }
        });
        let t = Self {
            tx,
            out: Arc::default(),
            busy: Arc::default(),
            busy_since: Arc::default(),
            start: Instant::now(),
        };
        t.spawn_spinner();
        t
    }

    pub async fn read_line(&self, prompt: &str) -> Option<String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(ReadReq {
                prompt: prompt.into(),
                reply,
            })
            .ok()?;
        rx.await.ok().flatten()
    }

    pub fn set_busy(&self, b: bool) {
        self.busy_since
            .store(self.start.elapsed().as_millis() as u64, Ordering::SeqCst);
        self.busy.store(b, Ordering::SeqCst);
        if !b {
            self.clear_line();
        }
    }

    fn clear_line(&self) {
        let _g = self.out.lock().unwrap();
        eprint!("\r\x1b[K");
        let _ = std::io::stderr().flush();
    }

    fn spawn_spinner(&self) {
        let t = self.clone();
        tokio::spawn(async move {
            let frames = crate::banner::SPINNER;
            let mode = crate::banner::color_mode();
            let mut i = 0;
            loop {
                tokio::time::sleep(Duration::from_millis(120)).await;
                if !t.busy.load(Ordering::SeqCst) {
                    continue;
                }
                let secs = (t.start.elapsed().as_millis() as u64)
                    .saturating_sub(t.busy_since.load(Ordering::SeqCst))
                    / 1000;
                let _g = t.out.lock().unwrap();
                let star = crate::banner::gradient(
                    frames[i % frames.len()],
                    (i % 20) as f32 / 20.0,
                    (i % 20) as f32 / 20.0,
                    mode,
                );
                eprint!("\r\x1b[K{star} {DIM}working… {secs}s · ctrl+c to interrupt{RESET}");
                let _ = std::io::stderr().flush();
                i += 1;
            }
        });
    }

    /// Print a block of text without colliding with the spinner.
    pub fn print(&self, s: &str) {
        let _g = self.out.lock().unwrap();
        eprint!("\r\x1b[K");
        println!("{s}");
        let _ = std::io::stdout().flush();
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
        _ => None,
    }
    .unwrap_or_else(|| input.to_string());
    s.chars().take(120).collect()
}

pub fn render_event(term: &Term, e: &AgentEvent, verbose: bool) {
    let tag = |agent: &str| {
        if agent == "main" {
            String::new()
        } else {
            format!("{MAGENTA}[{agent}]{RESET} ")
        }
    };
    match e {
        AgentEvent::AssistantText { agent, text } => {
            term.print(&format!("{}{}\n", tag(agent), text.trim()))
        }
        AgentEvent::ToolStart {
            agent, name, input, ..
        } => {
            if name == "TodoWrite" {
                let items = input["todos"].as_array().cloned().unwrap_or_default();
                let mut s = format!("{}{BLUE}● Todos{RESET}", tag(agent));
                for i in items {
                    let (m, c) = match i["status"].as_str() {
                        Some("completed") => ("☒", DIM),
                        Some("in_progress") => ("◐", BOLD),
                        _ => ("☐", ""),
                    };
                    s += &format!("\n  {c}{m} {}{RESET}", i["content"].as_str().unwrap_or(""));
                }
                term.print(&s);
            } else {
                term.print(&format!(
                    "{}{}⏺{RESET} {BOLD}{name}{RESET}({})",
                    tag(agent),
                    crate::banner::fg((34, 211, 238), crate::banner::color_mode()),
                    short_input(name, input)
                ));
            }
        }
        AgentEvent::ToolEnd {
            name,
            output,
            is_error,
            ..
        } => {
            if name == "TodoWrite" {
                return;
            }
            let n = if verbose {
                200
            } else if *is_error {
                8
            } else {
                3
            };
            let color = if *is_error { RED } else { DIM };
            term.print(&format!("  {color}⎿  {}{RESET}", first_lines(output, n)));
        }
        AgentEvent::PermissionDenied { tool, reason, .. } => {
            term.print(&format!("  {RED}✗ {tool}: {reason}{RESET}"))
        }
        AgentEvent::Notice { message } => term.print(&format!("{YELLOW}! {message}{RESET}")),
        AgentEvent::Compacted {
            before_tokens,
            after_tokens,
        } => term.print(&format!(
            "{DIM}⟳ context compacted: ~{before_tokens} → ~{after_tokens} tokens{RESET}"
        )),
        AgentEvent::Usage { .. } | AgentEvent::Done { .. } | AgentEvent::SessionStart { .. } => {}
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
        let was_busy = self.term.busy.load(Ordering::SeqCst);
        self.term.set_busy(false);
        let who = if agent == "main" {
            String::new()
        } else {
            format!(" {MAGENTA}[{agent}]{RESET}")
        };
        self.term.print(&format!(
            "\n{YELLOW}┌ Permission required{RESET}{who}\n{YELLOW}│{RESET} {BOLD}{tool}{RESET}: {summary}\n{YELLOW}│{RESET} {DIM}{reason}{RESET}\n{YELLOW}└{RESET} [y] yes  [a] yes, and allow {BOLD}{always_rule}{RESET} for this session  [n] no  (or type what to do instead)"
        ));
        let ans = self
            .term
            .read_line(&format!("{YELLOW}? {RESET}"))
            .await
            .unwrap_or_default();
        if was_busy {
            self.term.set_busy(true);
        }
        match ans.trim().to_lowercase().as_str() {
            "y" | "yes" => Approval::Once,
            "a" | "always" => Approval::Always,
            "" | "n" | "no" => Approval::Deny(None),
            _ => Approval::Deny(Some(ans.trim().to_string())),
        }
    }

    async fn approve_plan(&self, plan: &str) -> Option<PermissionMode> {
        let was_busy = self.term.busy.load(Ordering::SeqCst);
        self.term.set_busy(false);
        self.term.print(&format!(
            "\n{CYAN}━━━━━━━━ Proposed plan ━━━━━━━━{RESET}\n{}\n{CYAN}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━{RESET}\n[a] approve, auto-accept edits  [y] approve, ask before edits  [n] keep planning",
            plan.trim()
        ));
        let ans = self
            .term
            .read_line(&format!("{CYAN}? {RESET}"))
            .await
            .unwrap_or_default();
        if was_busy {
            self.term.set_busy(true);
        }
        match ans.trim().to_lowercase().as_str() {
            "a" => Some(PermissionMode::AcceptEdits),
            "y" | "yes" => Some(PermissionMode::Default),
            _ => None,
        }
    }
}
