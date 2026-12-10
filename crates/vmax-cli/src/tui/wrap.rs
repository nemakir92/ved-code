//! Word-wrapping of styled text to an exact width, so the transcript can be scrolled line by
//! line (ratatui's own wrapping doesn't report how many rows it produced).

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

pub fn width_of(s: &str) -> usize {
    s.chars().map(|c| c.width().unwrap_or(0)).sum()
}

fn spans_width(spans: &[Span<'static>]) -> usize {
    spans.iter().map(|s| width_of(&s.content)).sum()
}

/// Wrap `content` into lines of at most `width` columns. `first` prefixes the first line and
/// `rest` every following one (e.g. "• " then "  " for list items). Embedded newlines start new
/// lines. Words longer than a line are split.
pub fn wrap(
    content: Vec<Span<'static>>,
    width: usize,
    first: Vec<Span<'static>>,
    rest: Vec<Span<'static>>,
) -> Vec<Line<'static>> {
    let width = width.max(8);
    // Split into tokens: (text, style), each a run of whitespace, a word, or a newline.
    let mut tokens: Vec<(String, Style)> = vec![];
    for span in content {
        let style = span.style;
        let mut cur = String::new();
        let mut cur_ws: Option<bool> = None;
        for ch in span.content.chars() {
            if ch == '\n' {
                if !cur.is_empty() {
                    tokens.push((std::mem::take(&mut cur), style));
                }
                tokens.push(("\n".into(), style));
                cur_ws = None;
                continue;
            }
            let ws = ch == ' ' || ch == '\t';
            if cur_ws.is_some() && cur_ws != Some(ws) {
                tokens.push((std::mem::take(&mut cur), style));
            }
            cur.push(if ch == '\t' { ' ' } else { ch });
            cur_ws = Some(ws);
        }
        if !cur.is_empty() {
            tokens.push((cur, style));
        }
    }

    let rest_w = spans_width(&rest);
    let mut lines: Vec<Line<'static>> = vec![];
    let mut line: Vec<Span<'static>> = first.clone();
    let mut cur_w = spans_width(&first);
    // True right after an automatic wrap: leading spaces there are dropped. Indentation at the
    // start of a logical line (first line, or after '\n') is kept.
    let mut wrapped = false;

    fn flush(line: &mut Vec<Span<'static>>, lines: &mut Vec<Line<'static>>) {
        while line.len() > 1
            && line
                .last()
                .map(|s| !s.content.is_empty() && s.content.chars().all(|c| c == ' '))
                .unwrap_or(false)
        {
            line.pop();
        }
        lines.push(Line::from(std::mem::take(line)));
    }

    for (text, style) in tokens {
        if text == "\n" {
            flush(&mut line, &mut lines);
            line = rest.clone();
            cur_w = rest_w;
            wrapped = false;
            continue;
        }
        let w = width_of(&text);
        if text.chars().all(|c| c == ' ') {
            if wrapped {
                continue;
            }
            if cur_w + w <= width {
                line.push(Span::styled(text, style));
                cur_w += w;
            } else {
                flush(&mut line, &mut lines);
                line = rest.clone();
                cur_w = rest_w;
                wrapped = true;
            }
            continue;
        }
        if cur_w + w > width && w <= width.saturating_sub(rest_w) && cur_w > rest_w {
            // The word fits on a fresh line: wrap before it.
            flush(&mut line, &mut lines);
            line = rest.clone();
            cur_w = rest_w;
        }
        if cur_w + w <= width {
            line.push(Span::styled(text, style));
            cur_w += w;
            wrapped = false;
            continue;
        }
        // Hard-split a word longer than a whole line.
        let mut chunk = String::new();
        let mut chunk_w = 0;
        for ch in text.chars() {
            let cw = ch.width().unwrap_or(0);
            if cur_w + chunk_w + cw > width {
                if !chunk.is_empty() {
                    line.push(Span::styled(std::mem::take(&mut chunk), style));
                }
                flush(&mut line, &mut lines);
                line = rest.clone();
                cur_w = rest_w;
                chunk_w = 0;
            }
            chunk.push(ch);
            chunk_w += cw;
        }
        if !chunk.is_empty() {
            cur_w += chunk_w;
            line.push(Span::styled(chunk, style));
        }
        wrapped = false;
    }
    if !line.is_empty() || lines.is_empty() {
        flush(&mut line, &mut lines);
    }
    lines
}

/// Cut a line to `width` columns, adding "…" when something was dropped (for code and tables).
pub fn truncate_line(line: Line<'static>, width: usize) -> Line<'static> {
    let mut out: Vec<Span<'static>> = vec![];
    let mut w = 0;
    let total: usize = line.spans.iter().map(|s| width_of(&s.content)).sum();
    if total <= width {
        return line;
    }
    let limit = width.saturating_sub(1);
    'outer: for s in line.spans {
        let mut kept = String::new();
        for ch in s.content.chars() {
            let cw = ch.width().unwrap_or(0);
            if w + cw > limit {
                if !kept.is_empty() {
                    out.push(Span::styled(kept, s.style));
                }
                break 'outer;
            }
            kept.push(ch);
            w += cw;
        }
        out.push(Span::styled(kept, s.style));
    }
    out.push(Span::styled("…", Style::default()));
    Line::from(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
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
    fn wraps_words_with_prefixes() {
        let out = wrap(
            vec![Span::raw("the quick brown fox jumps over the lazy dog")],
            16,
            vec![Span::raw("• ")],
            vec![Span::raw("  ")],
        );
        let t = text(&out);
        assert_eq!(t[0], "• the quick");
        assert!(t.iter().all(|l| width_of(l) <= 16), "{t:?}");
        assert!(t[1].starts_with("  "));
        assert_eq!(
            t.join(" ").split_whitespace().filter(|w| *w != "•").count(),
            9
        );
    }

    #[test]
    fn splits_long_words_and_newlines() {
        let out = wrap(
            vec![Span::raw("abcdefghijklmnopqrstuvwxyz\nnext")],
            10,
            vec![],
            vec![],
        );
        let t = text(&out);
        assert_eq!(t, vec!["abcdefghij", "klmnopqrst", "uvwxyz", "next"]);
    }

    #[test]
    fn truncates_with_ellipsis() {
        let l = truncate_line(Line::from("0123456789"), 6);
        assert_eq!(text(&[l]), vec!["01234…"]);
    }
}
