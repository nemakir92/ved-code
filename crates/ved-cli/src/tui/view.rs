//! Transcript entries and how each one is drawn: full for the agent you're talking to, one
//! compact line for everyone else.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::time::{Duration, Instant};

use super::markdown;
use super::theme;
use super::wrap::{truncate_line, width_of, wrap};

pub const SPINNER: [&str; 8] = ["✦", "✧", "✦", "✶", "✷", "✸", "✷", "✶"];

pub enum Kind {
    /// The startup banner (ANSI), drawn without wrapping.
    Banner(String),
    User(String),
    Assistant(String),
    /// The model's reasoning: streams live, then collapses (ctrl+o shows it all).
    Thinking {
        text: String,
        started: Instant,
        took: Option<Duration>,
    },
    Tool {
        name: String,
        summary: String,
        output: Option<String>,
        is_error: bool,
        started: Instant,
        took: Option<Duration>,
    },
    Todos(Vec<(String, String)>),
    Denied {
        tool: String,
        reason: String,
    },
    Message {
        from: String,
        to: String,
        text: String,
    },
    /// Text printed by commands and notices (may contain ANSI colours).
    Ansi(String),
    Plan(String),
}

pub struct Entry {
    /// Which agent this belongs to; "" = always shown in full.
    pub agent: String,
    pub kind: Kind,
    cache: Option<(Key, Vec<Line<'static>>)>,
}

#[derive(PartialEq, Clone, Copy)]
struct Key {
    width: u16,
    full: bool,
    expand: bool,
    rev: u64,
}

#[derive(PartialEq, Clone, Copy)]
pub enum Show {
    Full,
    Compact,
}

impl Entry {
    pub fn new(agent: impl Into<String>, kind: Kind) -> Self {
        Self {
            agent: agent.into(),
            kind,
            cache: None,
        }
    }

    pub fn invalidate(&mut self) {
        self.cache = None;
    }

    pub fn show(&self, focus: &str) -> Show {
        if self.agent.is_empty()
            || self.agent == focus
            || (focus == "main" && self.agent.contains(':'))
            || matches!(self.kind, Kind::Message { .. })
        {
            Show::Full
        } else {
            Show::Compact
        }
    }

    fn running(&self) -> bool {
        matches!(
            self.kind,
            Kind::Tool { output: None, .. } | Kind::Thinking { took: None, .. }
        )
    }

    /// Lines for this entry at `width`. Running tools animate, so they're never cached.
    pub fn lines(
        &mut self,
        width: u16,
        focus: &str,
        expand: bool,
        frame: usize,
    ) -> Vec<Line<'static>> {
        if matches!(&self.kind, Kind::Assistant(t) if t.trim().is_empty()) {
            return vec![];
        }
        if matches!(&self.kind, Kind::Thinking { text, took: Some(_), .. } if text.trim().is_empty())
        {
            return vec![];
        }
        let full = self.show(focus) == Show::Full;
        let key = Key {
            width,
            full,
            expand,
            rev: 0,
        };
        if !self.running() {
            if let Some((k, l)) = &self.cache {
                if *k == key {
                    return l.clone();
                }
            }
        }
        let w = width as usize;
        let lines = if full {
            self.render_full(w, expand, frame)
        } else {
            self.render_compact(w)
        };
        if !self.running() {
            self.cache = Some((key, lines.clone()));
        }
        lines
    }

    fn tag(&self) -> Vec<Span<'static>> {
        if self.agent.is_empty() || self.agent == "main" {
            vec![]
        } else {
            vec![Span::styled(
                format!("[{}] ", self.agent),
                Style::default()
                    .fg(theme::agent_color(&self.agent))
                    .add_modifier(Modifier::BOLD),
            )]
        }
    }

    fn render_compact(&self, w: usize) -> Vec<Line<'static>> {
        let dim = Style::default().fg(theme::DIM);
        let mut spans = self.tag();
        match &self.kind {
            Kind::Assistant(t) => spans.push(Span::styled(
                t.lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .to_string(),
                dim,
            )),
            Kind::Tool {
                name,
                summary,
                is_error,
                output,
                ..
            } => {
                if *is_error {
                    spans.push(Span::styled(
                        format!("✗ {name} failed"),
                        Style::default().fg(theme::RED),
                    ));
                } else if output.is_none() {
                    spans.push(Span::styled(format!("⏺ {name}({summary})"), dim));
                } else {
                    return vec![];
                }
            }
            Kind::Denied { tool, reason } => spans.push(Span::styled(
                format!("✗ {tool}: {reason}"),
                Style::default().fg(theme::RED),
            )),
            Kind::User(t) => spans.push(Span::styled(
                format!("you → {}: {}", self.agent, t.lines().next().unwrap_or("")),
                dim,
            )),
            _ => return vec![],
        }
        vec![truncate_line(Line::from(spans), w)]
    }

    fn render_full(&self, w: usize, expand: bool, frame: usize) -> Vec<Line<'static>> {
        let dim = Style::default().fg(theme::DIM);
        let mut out: Vec<Line<'static>> = match &self.kind {
            Kind::Banner(ansi) => {
                use ansi_to_tui::IntoText;
                match ansi.into_text() {
                    Ok(t) => t.lines.into_iter().map(|l| truncate_line(l, w)).collect(),
                    Err(_) => vec![Line::from(ansi.clone())],
                }
            }
            Kind::User(text) => {
                let bg = Style::default().bg(theme::USER_BG).fg(theme::TEXT);
                let lines = wrap(
                    vec![Span::styled(text.clone(), bg)],
                    w.saturating_sub(1),
                    vec![Span::styled(
                        "› ",
                        bg.fg(theme::ACCENT).add_modifier(Modifier::BOLD),
                    )],
                    vec![Span::styled("  ", bg)],
                );
                lines
                    .into_iter()
                    .map(|l| {
                        let pad = w.saturating_sub(l.width());
                        let mut spans = l.spans;
                        spans.push(Span::styled(" ".repeat(pad), bg));
                        Line::from(spans)
                    })
                    .collect()
            }
            Kind::Assistant(text) => {
                let mut first = self.tag();
                first.push(Span::styled("✦ ", Style::default().fg(theme::VIOLET)));
                let rest = vec![Span::raw(
                    " ".repeat(width_of(
                        &first
                            .iter()
                            .map(|s| s.content.to_string())
                            .collect::<String>(),
                    )),
                )];
                markdown::render(
                    text.trim(),
                    w,
                    Style::default().fg(theme::TEXT),
                    first,
                    rest,
                )
            }
            Kind::Thinking {
                text,
                started,
                took,
            } => {
                let st = Style::default()
                    .fg(theme::DIM)
                    .add_modifier(Modifier::ITALIC);
                let mut head = self.tag();
                head.push(Span::styled("✻ ", Style::default().fg(theme::VIOLET)));
                let lines: Vec<&str> = text.trim().lines().collect();
                match took {
                    None => {
                        let dots = [".  ", ".. ", "..."][frame % 3];
                        head.push(Span::styled(format!("Thinking{dots}"), st));
                    }
                    Some(d) => {
                        let secs = d.as_secs_f64();
                        head.push(Span::styled(
                            if secs >= 1.0 {
                                format!("Thought for {secs:.0}s")
                            } else {
                                "Thought".to_string()
                            },
                            st,
                        ));
                        if !expand {
                            head.push(Span::styled(
                                "  (ctrl+o to show)",
                                Style::default().fg(theme::FAINT),
                            ));
                        }
                    }
                }
                let _ = started;
                let mut v = vec![truncate_line(Line::from(head), w)];
                // While thinking: the latest three rows. Expanded: all of it.
                if expand || took.is_none() {
                    let bar = vec![Span::styled("  │ ", Style::default().fg(theme::FAINT))];
                    let mut rows: Vec<Line<'static>> = vec![];
                    for l in &lines {
                        rows.extend(wrap(
                            vec![Span::styled(l.to_string(), st)],
                            w,
                            bar.clone(),
                            bar.clone(),
                        ));
                    }
                    if !expand {
                        rows = rows.split_off(rows.len().saturating_sub(3));
                    }
                    v.extend(rows);
                }
                v
            }
            Kind::Plan(text) => {
                let mut v = vec![Line::from(vec![
                    Span::styled("◆ ", Style::default().fg(theme::ACCENT)),
                    Span::styled(
                        "Proposed plan",
                        Style::default()
                            .fg(theme::ACCENT)
                            .add_modifier(Modifier::BOLD),
                    ),
                ])];
                v.extend(markdown::render(
                    text.trim(),
                    w,
                    Style::default().fg(theme::TEXT),
                    vec![Span::styled("│ ", Style::default().fg(theme::ACCENT))],
                    vec![Span::styled("│ ", Style::default().fg(theme::ACCENT))],
                ));
                v
            }
            Kind::Tool {
                name,
                summary,
                output,
                is_error,
                started,
                took,
                ..
            } => {
                let (dot, dot_style) = match (output, is_error) {
                    (None, _) => (
                        if frame.is_multiple_of(2) {
                            "⏺"
                        } else {
                            "○"
                        },
                        Style::default().fg(theme::ACCENT),
                    ),
                    (Some(_), true) => ("⏺", Style::default().fg(theme::RED)),
                    (Some(_), false) => ("⏺", Style::default().fg(theme::GREEN)),
                };
                let mut head = self.tag();
                head.push(Span::styled(format!("{dot} "), dot_style));
                head.push(Span::styled(
                    name.clone(),
                    Style::default()
                        .fg(theme::TEXT)
                        .add_modifier(Modifier::BOLD),
                ));
                if !summary.is_empty() {
                    head.push(Span::styled(format!("({summary})"), dim));
                }
                let secs = took.unwrap_or_else(|| started.elapsed()).as_secs_f64();
                if output.is_none() && secs >= 1.0 {
                    head.push(Span::styled(
                        format!("  {secs:.0}s"),
                        Style::default().fg(theme::FAINT),
                    ));
                } else if secs >= 2.0 {
                    head.push(Span::styled(
                        format!("  {secs:.1}s"),
                        Style::default().fg(theme::FAINT),
                    ));
                }
                let mut v = vec![truncate_line(Line::from(head), w)];
                if let Some(o) = output {
                    v.extend(tool_output(name, o, *is_error, w, expand));
                }
                v
            }
            Kind::Todos(items) => {
                let mut v = vec![Line::from(vec![
                    Span::styled("⏺ ", Style::default().fg(theme::ACCENT)),
                    Span::styled("Todos", Style::default().add_modifier(Modifier::BOLD)),
                ])];
                for (status, text) in items {
                    let (mark, st) = match status.as_str() {
                        "completed" => (
                            "☒",
                            Style::default()
                                .fg(theme::DIM)
                                .add_modifier(Modifier::CROSSED_OUT),
                        ),
                        "in_progress" => (
                            "◐",
                            Style::default()
                                .fg(theme::TEXT)
                                .add_modifier(Modifier::BOLD),
                        ),
                        _ => ("☐", Style::default().fg(theme::TEXT)),
                    };
                    v.extend(wrap(
                        vec![Span::styled(text.clone(), st)],
                        w,
                        vec![Span::styled(
                            format!("  {mark} "),
                            st.remove_modifier(Modifier::CROSSED_OUT),
                        )],
                        vec![Span::raw("    ")],
                    ));
                }
                v
            }
            Kind::Denied { tool, reason } => {
                let mut first = self.tag();
                first.push(Span::styled("  ✗ ", Style::default().fg(theme::RED)));
                wrap(
                    vec![Span::styled(
                        format!("{tool}: {reason}"),
                        Style::default().fg(theme::RED),
                    )],
                    w,
                    first,
                    vec![Span::raw("    ")],
                )
            }
            Kind::Message { from, to, text } => {
                let who = |n: &str| -> Span<'static> {
                    let c = if n == "main" || n == "you" || n == "user" {
                        theme::TEXT
                    } else {
                        theme::agent_color(n)
                    };
                    Span::styled(
                        if n == "user" {
                            "you".to_string()
                        } else {
                            n.to_string()
                        },
                        Style::default().fg(c).add_modifier(Modifier::BOLD),
                    )
                };
                let mut v = vec![Line::from(vec![
                    Span::styled("✉ ", Style::default().fg(theme::VIOLET)),
                    who(from),
                    Span::styled(" → ", dim),
                    who(to),
                ])];
                let to_user = to == "user";
                let body: String = if to_user || expand {
                    text.trim().to_string()
                } else {
                    let ls: Vec<&str> = text.trim().lines().collect();
                    let mut s = ls.iter().take(3).cloned().collect::<Vec<_>>().join("\n");
                    if ls.len() > 3 {
                        s += &format!("\n… +{} lines", ls.len() - 3);
                    }
                    s
                };
                let st = if to_user {
                    Style::default().fg(theme::TEXT)
                } else {
                    dim
                };
                if to_user {
                    v.extend(markdown::render(
                        &body,
                        w,
                        st,
                        vec![Span::raw("  ")],
                        vec![Span::raw("  ")],
                    ));
                } else {
                    v.extend(wrap(
                        vec![Span::styled(body, st)],
                        w,
                        vec![Span::raw("  ")],
                        vec![Span::raw("  ")],
                    ));
                }
                v
            }
            Kind::Ansi(s) => {
                use ansi_to_tui::IntoText;
                let text = s
                    .into_text()
                    .unwrap_or_else(|_| ratatui::text::Text::from(s.clone()));
                text.lines
                    .into_iter()
                    .flat_map(|l| wrap(l.spans, w, vec![], vec![Span::raw("  ")]))
                    .collect()
            }
        };
        out.push(Line::default());
        out
    }
}

/// Tool output under the call: diffs coloured, long output collapsed.
fn tool_output(name: &str, o: &str, is_error: bool, w: usize, expand: bool) -> Vec<Line<'static>> {
    let dim = Style::default().fg(theme::DIM);
    let first = vec![Span::styled("  ⎿  ", Style::default().fg(theme::FAINT))];
    let rest = vec![Span::raw("     ")];
    let body = o.trim_end();
    if body.is_empty() {
        return vec![Line::from(vec![
            first[0].clone(),
            Span::styled("(no output)", dim),
        ])];
    }
    let is_diff = matches!(name, "Edit" | "Write" | "MultiEdit" | "ApplyPatch") && !is_error;
    let all: Vec<&str> = body.lines().collect();
    let limit = if expand {
        600
    } else if is_diff {
        18
    } else if is_error {
        8
    } else {
        3
    };
    let shown = &all[..all.len().min(limit)];
    let mut v: Vec<Line<'static>> = vec![];
    for (i, l) in shown.iter().enumerate() {
        let pre = if i == 0 { first.clone() } else { rest.clone() };
        if is_diff && i > 0 {
            let (st, text) = diff_style(l);
            let mut spans = pre;
            spans.push(Span::styled(text, st));
            let line = truncate_line(Line::from(spans), w);
            // Paint the whole row for added / removed lines.
            let pad = w.saturating_sub(line.width());
            let mut sp = line.spans;
            if let Some(bg) = st.bg {
                sp.push(Span::styled(" ".repeat(pad), Style::default().bg(bg)));
            }
            v.push(Line::from(sp));
        } else {
            let st = if is_error {
                Style::default().fg(theme::RED)
            } else {
                dim
            };
            v.extend(wrap(
                vec![Span::styled(l.to_string(), st)],
                w,
                pre,
                rest.clone(),
            ));
        }
    }
    if all.len() > shown.len() {
        v.push(Line::from(vec![
            rest[0].clone(),
            Span::styled(
                format!("… +{} lines (ctrl+o to expand)", all.len() - shown.len()),
                Style::default().fg(theme::FAINT),
            ),
        ]));
    }
    v
}

/// Style for one unified-diff line.
pub fn diff_style(l: &str) -> (Style, String) {
    if l.starts_with("@@") {
        (
            Style::default()
                .fg(theme::ACCENT)
                .add_modifier(Modifier::DIM),
            l.to_string(),
        )
    } else if l.starts_with('+') && !l.starts_with("+++") {
        (
            Style::default().fg(theme::GREEN).bg(theme::ADD_BG),
            l.to_string(),
        )
    } else if l.starts_with('-') && !l.starts_with("---") {
        (
            Style::default().fg(theme::RED).bg(theme::DEL_BG),
            l.to_string(),
        )
    } else {
        (Style::default().fg(theme::DIM), l.to_string())
    }
}

/// A coloured diff for the approval panel.
pub fn diff_lines(diff: &str, w: usize) -> Vec<Line<'static>> {
    diff.lines()
        .map(|l| {
            let (st, text) = diff_style(l);
            let line = truncate_line(Line::from(Span::styled(text, st)), w);
            let pad = w.saturating_sub(line.width());
            let mut sp = line.spans;
            if let Some(bg) = st.bg {
                sp.push(Span::styled(" ".repeat(pad), Style::default().bg(bg)));
            }
            Line::from(sp)
        })
        .collect()
}
