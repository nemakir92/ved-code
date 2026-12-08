//! Markdown → styled, pre-wrapped terminal lines (headings, emphasis, lists, quotes, tables,
//! links, and syntax-highlighted code blocks).

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::sync::OnceLock;

use super::theme;
use super::wrap::{truncate_line, width_of, wrap};

fn syntaxes() -> &'static syntect::parsing::SyntaxSet {
    static S: OnceLock<syntect::parsing::SyntaxSet> = OnceLock::new();
    S.get_or_init(syntect::parsing::SyntaxSet::load_defaults_newlines)
}

fn code_theme() -> &'static syntect::highlighting::Theme {
    static T: OnceLock<syntect::highlighting::Theme> = OnceLock::new();
    T.get_or_init(|| {
        let mut ts = syntect::highlighting::ThemeSet::load_defaults();
        ts.themes
            .remove("base16-ocean.dark")
            .unwrap_or_else(|| ts.themes.into_values().next().expect("a bundled theme"))
    })
}

/// Highlight a code block into spans per line (no wrapping).
pub fn highlight(code: &str, lang: &str) -> Vec<Vec<Span<'static>>> {
    use syntect::easy::HighlightLines;
    use syntect::util::LinesWithEndings;
    let ss = syntaxes();
    let lang = lang.split([',', ' ']).next().unwrap_or("").trim();
    let syntax = (!lang.is_empty())
        .then(|| ss.find_syntax_by_token(lang))
        .flatten()
        .or_else(|| {
            code.lines()
                .next()
                .and_then(|l| ss.find_syntax_by_first_line(l))
        });
    let Some(syntax) = syntax else {
        return code
            .lines()
            .map(|l| {
                vec![Span::styled(
                    l.to_string(),
                    Style::default().fg(theme::CODE),
                )]
            })
            .collect();
    };
    let mut h = HighlightLines::new(syntax, code_theme());
    let mut out = vec![];
    for line in LinesWithEndings::from(code) {
        let spans = match h.highlight_line(line, ss) {
            Ok(ranges) => ranges
                .into_iter()
                .map(|(st, text)| {
                    let c = st.foreground;
                    let mut s = Style::default().fg(Color::Rgb(c.r, c.g, c.b));
                    if st
                        .font_style
                        .contains(syntect::highlighting::FontStyle::BOLD)
                    {
                        s = s.add_modifier(Modifier::BOLD);
                    }
                    Span::styled(text.trim_end_matches(['\n', '\r']).to_string(), s)
                })
                .collect(),
            Err(_) => vec![Span::raw(line.trim_end().to_string())],
        };
        out.push(spans);
    }
    out
}

struct ListState {
    next: Option<u64>,
}

struct Table {
    rows: Vec<Vec<Vec<Span<'static>>>>,
    header_rows: usize,
    in_head: bool,
}

struct R {
    width: usize,
    out: Vec<Line<'static>>,
    first: Vec<Span<'static>>,
    rest: Vec<Span<'static>>,
    cur: Vec<Span<'static>>,
    styles: Vec<Style>,
    lists: Vec<ListState>,
    /// Marker waiting to be printed on the first line of the current list item.
    marker: Option<String>,
    quote: usize,
    code: Option<(String, String)>,
    link: Option<String>,
    table: Option<Table>,
    blocks: usize,
}

impl R {
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or_default()
    }

    fn push_style(&mut self, f: impl FnOnce(Style) -> Style) {
        let s = f(self.style());
        self.styles.push(s);
    }

    /// Prefix for the next output line: caller prefix + quote bars + list indentation.
    fn prefixes(&mut self) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
        let base_first = if self.out.is_empty() {
            self.first.clone()
        } else {
            self.rest.clone()
        };
        let mut common: Vec<Span<'static>> = vec![];
        for _ in 0..self.quote {
            common.push(Span::styled("│ ", Style::default().fg(theme::DIM)));
        }
        let depth = self.lists.len();
        let indent = "  ".repeat(depth.saturating_sub(1));
        let (mf, mr) = match self.marker.take() {
            Some(m) => {
                let pad = " ".repeat(width_of(&m));
                (format!("{indent}{m}"), format!("{indent}{pad}"))
            }
            None if depth > 0 => {
                let pad = "  ".repeat(depth);
                (pad.clone(), pad)
            }
            None => (String::new(), String::new()),
        };
        let mut f = base_first;
        f.extend(common.clone());
        if !mf.is_empty() {
            f.push(Span::styled(mf, Style::default().fg(theme::ACCENT)));
        }
        let mut r = self.rest.clone();
        r.extend(common);
        if !mr.is_empty() {
            r.push(Span::raw(mr));
        }
        (f, r)
    }

    fn gap(&mut self) {
        // Blank line between top-level blocks; lists stay tight.
        if self.blocks > 0 && self.lists.is_empty() && self.table.is_none() {
            if self.out.last().map(|l| l.width() > 0).unwrap_or(false) {
                let p = if self.quote > 0 {
                    vec![Span::styled("│", Style::default().fg(theme::DIM))]
                } else {
                    self.rest.clone()
                };
                self.out.push(Line::from(p));
            }
        }
    }

    fn flush(&mut self) {
        if self.cur.is_empty() {
            return;
        }
        let content = std::mem::take(&mut self.cur);
        let (f, r) = self.prefixes();
        let lines = wrap(content, self.width, f, r);
        self.out.extend(lines);
        self.blocks += 1;
    }

    fn text(&mut self, t: &str) {
        if let Some(tb) = &mut self.table {
            let st = self.styles.last().copied().unwrap_or_default();
            if let Some(row) = tb.rows.last_mut() {
                if let Some(cell) = row.last_mut() {
                    cell.push(Span::styled(t.to_string(), st));
                }
            }
            return;
        }
        let st = self.style();
        self.cur.push(Span::styled(t.to_string(), st));
    }

    fn code_block(&mut self, lang: &str, code: &str) {
        self.gap();
        let (f, r) = self.prefixes();
        let pad = Span::styled("  ", Style::default());
        let hl = highlight(code, lang);
        let label =
            (!lang.is_empty()).then(|| lang.split([',', ' ']).next().unwrap_or("").to_string());
        if let Some(l) = label.filter(|l| !l.is_empty()) {
            let mut head = f.clone();
            head.push(Span::styled(
                format!("  {l}"),
                Style::default().fg(theme::DIM),
            ));
            self.out.push(Line::from(head));
        }
        for (i, spans) in hl.into_iter().enumerate() {
            let mut first = if i == 0 && self.out.is_empty() {
                f.clone()
            } else {
                r.clone()
            };
            first.push(pad.clone());
            let mut cont = r.clone();
            cont.push(Span::raw("    "));
            if spans.iter().all(|s| s.content.is_empty()) {
                self.out.push(Line::from(first));
            } else {
                self.out.extend(wrap(spans, self.width, first, cont));
            }
        }
        self.blocks += 1;
    }

    fn render_table(&mut self, t: Table) {
        self.gap();
        let cols = t.rows.iter().map(|r| r.len()).max().unwrap_or(0);
        if cols == 0 {
            return;
        }
        let cell_w = |c: &Vec<Span<'static>>| c.iter().map(|s| width_of(&s.content)).sum::<usize>();
        let mut widths = vec![0usize; cols];
        for r in &t.rows {
            for (i, c) in r.iter().enumerate() {
                widths[i] = widths[i].max(cell_w(c));
            }
        }
        let (prefix, _) = self.prefixes();
        let avail = self.width.saturating_sub(width_of(
            &prefix
                .iter()
                .map(|s| s.content.to_string())
                .collect::<String>(),
        ));
        let sep = 3; // " │ "
        let total: usize = widths.iter().sum::<usize>() + sep * (cols - 1);
        if total > avail && avail > cols * 4 {
            // Shrink the widest columns until the table fits.
            let mut over = total - avail;
            while over > 0 {
                let (i, _) = widths.iter().enumerate().max_by_key(|(_, w)| **w).unwrap();
                if widths[i] <= 4 {
                    break;
                }
                widths[i] -= 1;
                over -= 1;
            }
        }
        let dim = Style::default().fg(theme::DIM);
        for (ri, row) in t.rows.iter().enumerate() {
            let mut spans = self.rest.clone();
            for (ci, w) in widths.iter().enumerate() {
                if ci > 0 {
                    spans.push(Span::styled(" │ ", dim));
                }
                let cell = row.get(ci).cloned().unwrap_or_default();
                let cw = cell_w(&cell);
                let line = truncate_line(Line::from(cell), *w);
                let lw = line.width();
                for mut s in line.spans {
                    if ri < t.header_rows {
                        s.style = s.style.add_modifier(Modifier::BOLD);
                    }
                    spans.push(s);
                }
                let _ = cw;
                spans.push(Span::raw(" ".repeat(w.saturating_sub(lw))));
            }
            self.out.push(Line::from(spans));
            if ri + 1 == t.header_rows {
                let rule: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
                let mut l = self.rest.clone();
                l.push(Span::styled(rule.join("─┼─"), dim));
                self.out.push(Line::from(l));
            }
        }
        self.blocks += 1;
    }
}

/// Render markdown to lines no wider than `width`. `first`/`rest` prefix the first and following
/// lines (used for the "✦ " bullet in front of a reply).
pub fn render(
    md: &str,
    width: usize,
    base: Style,
    first: Vec<Span<'static>>,
    rest: Vec<Span<'static>>,
) -> Vec<Line<'static>> {
    let mut r = R {
        width: width.max(10),
        out: vec![],
        first,
        rest,
        cur: vec![],
        styles: vec![base],
        lists: vec![],
        marker: None,
        quote: 0,
        code: None,
        link: None,
        table: None,
        blocks: 0,
    };
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for ev in Parser::new_ext(md, opts) {
        match ev {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    if r.marker.is_none() {
                        r.gap();
                    }
                }
                Tag::Heading { level, .. } => {
                    r.flush();
                    r.gap();
                    let color = match level {
                        HeadingLevel::H1 => theme::PINK,
                        HeadingLevel::H2 => theme::VIOLET,
                        _ => theme::TEXT,
                    };
                    r.push_style(|s| s.fg(color).add_modifier(Modifier::BOLD));
                }
                Tag::BlockQuote(_) => {
                    r.flush();
                    r.gap();
                    r.quote += 1;
                }
                Tag::CodeBlock(kind) => {
                    r.flush();
                    let lang = match kind {
                        CodeBlockKind::Fenced(l) => l.to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    r.code = Some((lang, String::new()));
                }
                Tag::List(start) => {
                    r.flush();
                    if r.lists.is_empty() {
                        r.gap();
                    }
                    r.lists.push(ListState { next: start });
                }
                Tag::Item => {
                    r.flush();
                    let m = match r.lists.last_mut() {
                        Some(ListState { next: Some(n) }) => {
                            let m = format!("{n}. ");
                            *n += 1;
                            m
                        }
                        _ => "• ".to_string(),
                    };
                    r.marker = Some(m);
                }
                Tag::Emphasis => r.push_style(|s| s.add_modifier(Modifier::ITALIC)),
                Tag::Strong => r.push_style(|s| s.add_modifier(Modifier::BOLD)),
                Tag::Strikethrough => r.push_style(|s| s.add_modifier(Modifier::CROSSED_OUT)),
                Tag::Link { dest_url, .. } => {
                    r.link = Some(dest_url.to_string());
                    r.push_style(|s| s.fg(theme::ACCENT).add_modifier(Modifier::UNDERLINED));
                }
                Tag::Table(_) => {
                    r.flush();
                    r.table = Some(Table {
                        rows: vec![],
                        header_rows: 0,
                        in_head: false,
                    });
                }
                Tag::TableHead => {
                    if let Some(t) = &mut r.table {
                        t.in_head = true;
                        t.rows.push(vec![]);
                    }
                }
                Tag::TableRow => {
                    if let Some(t) = &mut r.table {
                        t.rows.push(vec![]);
                    }
                }
                Tag::TableCell => {
                    if let Some(t) = &mut r.table {
                        if let Some(row) = t.rows.last_mut() {
                            row.push(vec![]);
                        }
                    }
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph => r.flush(),
                TagEnd::Heading(_) => {
                    r.flush();
                    r.styles.pop();
                }
                TagEnd::BlockQuote(_) => {
                    r.flush();
                    r.quote = r.quote.saturating_sub(1);
                }
                TagEnd::CodeBlock => {
                    if let Some((lang, code)) = r.code.take() {
                        r.code_block(&lang, code.trim_end_matches('\n'));
                    }
                }
                TagEnd::List(_) => {
                    r.flush();
                    r.lists.pop();
                    if r.lists.is_empty() {
                        r.blocks += 1;
                    }
                }
                TagEnd::Item => r.flush(),
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                    r.styles.pop();
                }
                TagEnd::Link => {
                    r.styles.pop();
                    if let Some(url) = r.link.take() {
                        let shown: String = r
                            .cur
                            .iter()
                            .rev()
                            .take(1)
                            .map(|s| s.content.to_string())
                            .collect();
                        if !url.is_empty() && shown.trim() != url && !url.starts_with('#') {
                            r.cur.push(Span::styled(
                                format!(" ({url})"),
                                Style::default().fg(theme::DIM),
                            ));
                        }
                    }
                }
                TagEnd::TableHead => {
                    if let Some(t) = &mut r.table {
                        t.in_head = false;
                        t.header_rows = t.rows.len();
                    }
                }
                TagEnd::Table => {
                    if let Some(t) = r.table.take() {
                        r.render_table(t);
                    }
                }
                _ => {}
            },
            Event::Text(t) => {
                if let Some((_, code)) = &mut r.code {
                    code.push_str(&t);
                } else {
                    r.text(&t);
                }
            }
            Event::Code(t) => {
                let st = Style::default().fg(theme::CODE);
                if let Some(tb) = &mut r.table {
                    if let Some(cell) = tb.rows.last_mut().and_then(|row| row.last_mut()) {
                        cell.push(Span::styled(t.to_string(), st));
                    }
                } else {
                    r.cur.push(Span::styled(t.to_string(), st));
                }
            }
            Event::SoftBreak => r.text(" "),
            Event::HardBreak => r.text("\n"),
            Event::Rule => {
                r.flush();
                r.gap();
                let w = r.width.min(48);
                let mut l = r.rest.clone();
                l.push(Span::styled("─".repeat(w), Style::default().fg(theme::DIM)));
                r.out.push(Line::from(l));
                r.blocks += 1;
            }
            Event::TaskListMarker(done) => {
                r.text(if done { "☒ " } else { "☐ " });
            }
            Event::Html(h) | Event::InlineHtml(h) => {
                let st = Style::default().fg(theme::DIM);
                r.cur.push(Span::styled(h.to_string(), st));
            }
            _ => {}
        }
    }
    r.flush();
    if let Some((lang, code)) = r.code.take() {
        r.code_block(&lang, &code);
    }
    if r.out.is_empty() {
        r.out.push(Line::from(r.first.clone()));
    }
    r.out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn renders_common_blocks() {
        let md = "# Title\n\nSome **bold** and `code`.\n\n- one\n- two\n  continued\n\n1. first\n2. second\n\n```rust\nfn main() {}\n```\n\n> quoted\n\n| a | b |\n|---|---|\n| 1 | 2 |\n";
        let out = plain(&render(md, 60, Style::default(), vec![], vec![]));
        assert_eq!(out[0], "Title");
        assert!(out.contains(&"Some bold and code.".to_string()), "{out:#?}");
        assert!(out.iter().any(|l| l == "• one"));
        assert!(out.iter().any(|l| l.starts_with("• two")));
        assert!(out.iter().any(|l| l == "1. first"));
        assert!(out.iter().any(|l| l == "2. second"));
        assert!(out.iter().any(|l| l.contains("fn main() {}")));
        assert!(out.iter().any(|l| l.starts_with("│ quoted")));
        assert!(out
            .iter()
            .any(|l| l.contains("a") && l.contains("│") && l.contains("b")));
        assert!(out.iter().all(|l| width_of(l) <= 60));
    }

    #[test]
    fn prefixes_first_line_only() {
        let out = plain(&render(
            "word ".repeat(30).trim(),
            30,
            Style::default(),
            vec![Span::raw("✦ ")],
            vec![Span::raw("  ")],
        ));
        assert!(out[0].starts_with("✦ word"));
        assert!(out[1].starts_with("  word"));
    }

    #[test]
    fn highlights_code() {
        let h = highlight("let x = 1;\n", "rust");
        assert!(h[0].len() > 1, "expected several styled spans");
    }
}
