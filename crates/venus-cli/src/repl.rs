//! Classic line-based interactive mode (`venus --classic`, or when the terminal can't host the
//! full-screen UI). Agents run as background actors, so the prompt stays live: you can steer
//! the running agent, switch agents with /agent, and answer permission requests (y / a / n).

use anyhow::Result;
use std::path::PathBuf;
use std::sync::Arc;

use crate::session::{launch, Flow, Ui};
use crate::term::{
    render_event, Input, Term, TermApprover, BOLD, CYAN, DIM, GREEN, MAGENTA, RED, RESET, YELLOW,
};
use crate::Cli;
use venus_core::security::permissions::PermissionMode;
use venus_core::types::AgentEvent;

pub async fn run(cli: &Cli, cwd: PathBuf, initial: String) -> Result<i32> {
    let t = Term::start(cli.verbose);
    let tr = t.clone();
    let sink: venus_core::tools::EventSink = Arc::new(move |e: AgentEvent| render_event(&tr, &e));
    let approver = Arc::new(TermApprover { term: t.clone() });
    let launched = launch(cli, cwd, approver, sink, &initial).await?;
    for w in &launched.warnings {
        t.print(&format!("{YELLOW}warning: {w}{RESET}"));
    }
    t.print(&crate::banner::render(&launched.banner.borrow()));
    if let Some(n) = crate::update::notice().await {
        t.print(&format!("{CYAN}{n}{RESET}"));
    }
    let session = launched.session.clone();

    loop {
        let focus = t.focus();
        let badge = match session.mode() {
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
        let to = if focus == "main" {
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
                if session.interrupt(&focus) {
                    t.print(&format!(
                        "{YELLOW}⏹ interrupting {focus} — type what it should do instead{RESET}"
                    ));
                } else {
                    t.print(&format!(
                        "{DIM}(nothing running in {focus}; ctrl+d exits){RESET}"
                    ));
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
        match session.submit(&t as &dyn Ui, &line).await {
            Ok(Flow::Exit) => break,
            Ok(Flow::Continue) => {}
            Err(e) => t.print(&format!("{RED}{e:#}{RESET}")),
        }
    }

    t.print(&format!("{DIM}shutting down…{RESET}"));
    let cost = session.tracker.cost_label();
    let sid = launched.session_id();
    if let Some(r) = launched.shutdown().await {
        t.print(&r);
    }
    t.print(&format!(
        "{DIM}session {sid}{} · resume with: venus -r {sid}{RESET}",
        cost.map(|c| format!(" · {c}")).unwrap_or_default()
    ));
    Ok(0)
}
