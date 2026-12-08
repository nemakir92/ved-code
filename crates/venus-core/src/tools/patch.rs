//! ApplyPatch: change several files in one atomic step, with one approval showing every diff.
//!
//! Accepts two formats:
//! * the envelope format (`*** Begin Patch` / `*** Update File: path` / `@@` / `-old` / `+new`),
//! * ordinary unified diffs (`--- a/path` / `+++ b/path` / `@@ -1,3 +1,4 @@`), as `git diff` prints.
//!
//! Hunks are located by their context and removed lines, not by line numbers, tolerating
//! trailing-whitespace and indentation drift. Either every file changes or none does.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::PathBuf;

use super::{s, truncate_middle, Tool, ToolCtx, ToolOutput};
use crate::security::permissions::{Subject, ToolKind};

#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    /// `@@ text`: a line to find first; the chunk applies after it.
    pub anchor: Option<String>,
    pub old: Vec<String>,
    pub new: Vec<String>,
    /// The chunk must sit at the end of the file.
    pub eof: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FileOp {
    Add {
        path: String,
        content: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
        chunks: Vec<Chunk>,
    },
}

impl FileOp {
    pub fn paths(&self) -> Vec<&str> {
        match self {
            FileOp::Add { path, .. } | FileOp::Delete { path } => vec![path],
            FileOp::Update { path, move_to, .. } => {
                let mut v = vec![path.as_str()];
                if let Some(m) = move_to {
                    v.push(m);
                }
                v
            }
        }
    }
}

pub fn parse(patch: &str) -> Result<Vec<FileOp>, String> {
    let text = patch.replace("\r\n", "\n");
    let t = text.trim_start();
    let ops = if t.starts_with("*** Begin Patch") || t.starts_with("*** ") {
        parse_envelope(t)?
    } else if t.contains("\n+++ ") || t.starts_with("--- ") || t.starts_with("diff --git") {
        parse_unified(t)?
    } else {
        return Err("unrecognised patch: start with `*** Begin Patch` or a unified diff (`--- a/file` / `+++ b/file`)".into());
    };
    if ops.is_empty() {
        return Err("the patch changes no files".into());
    }
    Ok(ops)
}

fn parse_envelope(t: &str) -> Result<Vec<FileOp>, String> {
    let mut ops = vec![];
    let mut lines = t.lines().peekable();
    while let Some(line) = lines.next() {
        let line = line.trim_end();
        if line == "*** Begin Patch" || line.is_empty() {
            continue;
        }
        if line == "*** End Patch" {
            break;
        }
        if let Some(p) = line.strip_prefix("*** Add File: ") {
            let mut content = String::new();
            while let Some(l) = lines.peek() {
                if l.starts_with("*** ") {
                    break;
                }
                let l = lines.next().unwrap();
                match l.strip_prefix('+') {
                    Some(x) => {
                        content.push_str(x);
                        content.push('\n');
                    }
                    None if l.is_empty() => content.push('\n'),
                    None => {
                        return Err(format!(
                            "Add File {p}: every line must start with '+', got: {l}"
                        ))
                    }
                }
            }
            ops.push(FileOp::Add {
                path: p.trim().into(),
                content,
            });
        } else if let Some(p) = line.strip_prefix("*** Delete File: ") {
            ops.push(FileOp::Delete {
                path: p.trim().into(),
            });
        } else if let Some(p) = line.strip_prefix("*** Update File: ") {
            let mut move_to = None;
            if let Some(m) = lines.peek().and_then(|l| l.strip_prefix("*** Move to: ")) {
                move_to = Some(m.trim().to_string());
                lines.next();
            }
            let mut body = vec![];
            while let Some(l) = lines.peek() {
                if l.starts_with("*** ") && !l.starts_with("*** End of File") {
                    break;
                }
                body.push(lines.next().unwrap().to_string());
            }
            let chunks = parse_chunks(&body, p)?;
            if chunks.is_empty() && move_to.is_none() {
                return Err(format!("Update File {p}: no changes given"));
            }
            ops.push(FileOp::Update {
                path: p.trim().into(),
                move_to,
                chunks,
            });
        } else {
            return Err(format!("unexpected line in patch: {line}"));
        }
    }
    Ok(ops)
}

/// Hunk bodies shared by both formats. `@@` starts a new chunk (its text, if any, is an anchor).
fn parse_chunks(body: &[String], path: &str) -> Result<Vec<Chunk>, String> {
    let mut chunks = vec![];
    let mut cur: Option<Chunk> = None;
    let flush = |cur: &mut Option<Chunk>, chunks: &mut Vec<Chunk>| {
        if let Some(c) = cur.take() {
            if !(c.old.is_empty() && c.new.is_empty()) {
                chunks.push(c);
            }
        }
    };
    for l in body {
        if let Some(rest) = l.strip_prefix("@@") {
            flush(&mut cur, &mut chunks);
            // Unified-diff headers carry line numbers (`-12,3 +12,4 @@ fn x`): keep only the
            // trailing text as an anchor.
            let anchor = match rest.trim().strip_prefix('-') {
                Some(_) => rest.splitn(3, "@@").nth(1).map(|x| x.trim().to_string()),
                None => Some(rest.trim().trim_end_matches("@@").trim().to_string()),
            }
            .filter(|a| !a.is_empty());
            cur = Some(Chunk {
                anchor,
                old: vec![],
                new: vec![],
                eof: false,
            });
            continue;
        }
        if l.starts_with("*** End of File") {
            if let Some(c) = cur.as_mut() {
                c.eof = true;
            }
            continue;
        }
        if l.starts_with("\\ No newline") {
            continue;
        }
        let c = cur.get_or_insert(Chunk {
            anchor: None,
            old: vec![],
            new: vec![],
            eof: false,
        });
        match l.chars().next() {
            Some('+') => c.new.push(l[1..].to_string()),
            Some('-') => c.old.push(l[1..].to_string()),
            Some(' ') => {
                c.old.push(l[1..].to_string());
                c.new.push(l[1..].to_string());
            }
            None => {
                c.old.push(String::new());
                c.new.push(String::new());
            }
            _ => {
                return Err(format!(
                    "{path}: hunk lines must start with ' ', '-' or '+', got: {l}"
                ))
            }
        }
    }
    flush(&mut cur, &mut chunks);
    Ok(chunks)
}

fn parse_unified(t: &str) -> Result<Vec<FileOp>, String> {
    let lines: Vec<&str> = t.lines().collect();
    let mut ops = vec![];
    let mut i = 0;
    let strip = |p: &str| -> String {
        let p = p.split('\t').next().unwrap_or(p).trim();
        p.strip_prefix("a/")
            .or_else(|| p.strip_prefix("b/"))
            .unwrap_or(p)
            .to_string()
    };
    while i < lines.len() {
        let l = lines[i];
        if let (Some(old), Some(new)) = (
            l.strip_prefix("--- "),
            lines.get(i + 1).and_then(|n| n.strip_prefix("+++ ")),
        ) {
            i += 2;
            let mut body = vec![];
            while i < lines.len()
                && !lines[i].starts_with("--- ")
                && !lines[i].starts_with("diff --git")
            {
                body.push(lines[i].to_string());
                i += 1;
            }
            let (old, new) = (old.trim(), new.trim());
            if new == "/dev/null" {
                ops.push(FileOp::Delete { path: strip(old) });
            } else if old == "/dev/null" {
                let content: String = body
                    .iter()
                    .filter(|l| l.starts_with('+'))
                    .map(|l| format!("{}\n", &l[1..]))
                    .collect();
                ops.push(FileOp::Add {
                    path: strip(new),
                    content,
                });
            } else {
                let (from, to) = (strip(old), strip(new));
                ops.push(FileOp::Update {
                    chunks: parse_chunks(&body, &from)?,
                    move_to: (from != to).then_some(to),
                    path: from,
                });
            }
        } else {
            i += 1; // `diff --git`, `index …` and other preamble
        }
    }
    Ok(ops)
}

/// Find `needle` in `hay` at or after `from`: exact, then ignoring trailing space, then ignoring
/// surrounding space. With `eof`, prefer a match at the very end.
fn seek(hay: &[String], needle: &[String], from: usize, eof: bool) -> Option<usize> {
    if needle.is_empty() {
        return Some(if eof { hay.len() } else { from.min(hay.len()) });
    }
    if needle.len() > hay.len() {
        return None;
    }
    let cmps: [fn(&str, &str) -> bool; 3] = [
        |a, b| a == b,
        |a, b| a.trim_end() == b.trim_end(),
        |a, b| a.trim() == b.trim(),
    ];
    for eq in cmps {
        let last = hay.len() - needle.len();
        if eof
            && (from..=last).contains(&last)
            && needle.iter().zip(&hay[last..]).all(|(n, h)| eq(h, n))
        {
            return Some(last);
        }
        for start in from..=last {
            if needle.iter().zip(&hay[start..]).all(|(n, h)| eq(h, n)) {
                return Some(start);
            }
        }
    }
    None
}

/// Apply chunks to `text`, keeping its line endings and final newline.
pub fn apply_chunks(text: &str, chunks: &[Chunk], path: &str) -> Result<String, String> {
    let crlf = text.contains("\r\n");
    let had_final_nl = text.ends_with('\n') || text.is_empty();
    let norm = text.replace("\r\n", "\n");
    let mut lines: Vec<String> = norm.split('\n').map(String::from).collect();
    if had_final_nl {
        lines.pop(); // the empty piece after the final newline
    }
    let mut edits: Vec<(usize, usize, Vec<String>)> = vec![];
    let mut cursor = 0usize;
    for (n, c) in chunks.iter().enumerate() {
        if let Some(a) = &c.anchor {
            match lines[cursor..].iter().position(|l| l.contains(a.as_str())) {
                Some(i) => cursor += i + 1,
                None => {
                    // An anchor that doesn't match is only a hint; fall back to the hunk itself.
                }
            }
        }
        let at = seek(&lines, &c.old, cursor, c.eof)
            .or_else(|| seek(&lines, &c.old, 0, c.eof))
            .ok_or_else(|| {
                format!(
                    "{path}: hunk {} did not match the file. Expected these lines:\n{}\nRe-read the file and make the context and '-' lines match it exactly.",
                    n + 1,
                    c.old.iter().take(12).map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n")
                )
            })?;
        let end = at + c.old.len();
        if !c.old.is_empty()
            && edits
                .iter()
                .any(|(s, len, _)| *len > 0 && at < s + len && *s < end)
        {
            return Err(format!("{path}: hunk {} overlaps an earlier hunk", n + 1));
        }
        edits.push((at, c.old.len(), c.new.clone()));
        cursor = at + c.old.len();
    }
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    for (at, len, new) in edits {
        lines.splice(at..at + len, new);
    }
    let nl = if crlf { "\r\n" } else { "\n" };
    let mut out = lines.join(nl);
    if had_final_nl && !out.is_empty() {
        out.push_str(nl);
    }
    Ok(out)
}

/// What one file will look like after the patch.
pub struct Planned {
    pub path: PathBuf,
    pub old: Option<String>,
    /// None = delete.
    pub new: Option<String>,
}

pub fn plan(ops: &[FileOp], ctx: &ToolCtx) -> Result<Vec<Planned>, String> {
    let mut out: Vec<Planned> = vec![];
    for op in ops {
        match op {
            FileOp::Add { path, content } => {
                let p = ctx.resolve(path);
                if p.exists() {
                    return Err(format!(
                        "{path} already exists; use *** Update File to change it"
                    ));
                }
                out.push(Planned {
                    path: p,
                    old: None,
                    new: Some(content.clone()),
                });
            }
            FileOp::Delete { path } => {
                let p = ctx.resolve(path);
                let old = std::fs::read_to_string(&p).map_err(|e| format!("{path}: {e}"))?;
                out.push(Planned {
                    path: p,
                    old: Some(old),
                    new: None,
                });
            }
            FileOp::Update {
                path,
                move_to,
                chunks,
            } => {
                let p = ctx.resolve(path);
                let old = std::fs::read_to_string(&p).map_err(|e| format!("{path}: {e}"))?;
                let new = apply_chunks(&old, chunks, path)?;
                match move_to {
                    Some(m) => {
                        let dest = ctx.resolve(m);
                        if dest.exists() {
                            return Err(format!("cannot move {path} to {m}: it already exists"));
                        }
                        out.push(Planned {
                            path: p,
                            old: Some(old),
                            new: None,
                        });
                        out.push(Planned {
                            path: dest,
                            old: None,
                            new: Some(new),
                        });
                    }
                    None => out.push(Planned {
                        path: p,
                        old: Some(old),
                        new: Some(new),
                    }),
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    for p in &out {
        if !seen.insert(p.path.clone()) {
            return Err(format!(
                "{} appears twice in the patch; combine its changes",
                p.path.display()
            ));
        }
    }
    Ok(out)
}

fn rel(ctx: &ToolCtx, p: &std::path::Path) -> String {
    p.strip_prefix(&ctx.cwd).unwrap_or(p).display().to_string()
}

fn render_diff(ctx: &ToolCtx, planned: &[Planned], limit: usize) -> String {
    let mut out = String::new();
    for p in planned {
        let name = rel(ctx, &p.path);
        let (a, b) = (
            p.old.as_deref().unwrap_or(""),
            p.new.as_deref().unwrap_or(""),
        );
        let d = similar::TextDiff::from_lines(a, b);
        out.push_str(&format!(
            "--- {}\n+++ {}\n",
            if p.old.is_some() {
                format!("a/{name}")
            } else {
                "/dev/null".into()
            },
            if p.new.is_some() {
                format!("b/{name}")
            } else {
                "/dev/null".into()
            }
        ));
        for h in d.unified_diff().context_radius(2).iter_hunks() {
            out.push_str(&h.to_string());
        }
    }
    truncate_middle(&out, limit)
}

pub struct ApplyPatchTool;

#[async_trait]
impl Tool for ApplyPatchTool {
    fn name(&self) -> String {
        "ApplyPatch".into()
    }
    fn description(&self) -> String {
        "Change one or more files in a single atomic step (all files change or none). Best for edits spanning several files \
         or several places in one file. Read each file first. Format:\n\
         *** Begin Patch\n*** Update File: src/a.rs\n@@ fn handler\n context line\n-old line\n+new line\n\
         *** Add File: src/new.rs\n+line one\n*** Delete File: old.txt\n*** End Patch\n\
         Use `*** Move to: path` right after an Update line to rename. Keep ~3 context lines around each change; \
         `@@ text` (optional) names a nearby line such as a function signature to anchor the hunk. A unified diff \
         (`--- a/f` / `+++ b/f` / `@@`) is also accepted."
            .into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{"patch":{"type":"string","description":"The patch text"}},"required":["patch"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }
    fn subject(&self, input: &Value, ctx: &ToolCtx) -> Subject {
        self.subjects(input, ctx)
            .into_iter()
            .next()
            .unwrap_or(Subject::Path(ctx.cwd.clone()))
    }
    fn subjects(&self, input: &Value, ctx: &ToolCtx) -> Vec<Subject> {
        match parse(s(input, "patch").unwrap_or("")) {
            Ok(ops) => ops
                .iter()
                .flat_map(|o| o.paths())
                .map(|p| Subject::Path(ctx.resolve(p)))
                .collect(),
            // Unparseable: judge it as an edit of the workspace; the call itself will fail.
            Err(_) => vec![Subject::Path(ctx.cwd.clone())],
        }
    }
    fn proposed(&self, input: &Value, ctx: &ToolCtx) -> Vec<super::ProposedFile> {
        let Ok(ops) = parse(s(input, "patch").unwrap_or("")) else {
            return vec![];
        };
        plan(&ops, ctx)
            .map(|v| {
                v.into_iter()
                    .map(|p| super::ProposedFile {
                        path: p.path,
                        original: p.old,
                        proposed: p.new,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    fn preview(&self, input: &Value, ctx: &ToolCtx) -> Option<String> {
        let ops = parse(s(input, "patch")?).ok()?;
        let planned = plan(&ops, ctx).ok()?;
        Some(render_diff(ctx, &planned, 8000))
    }
    fn summarize(&self, input: &Value) -> String {
        match parse(s(input, "patch").unwrap_or("")) {
            Ok(ops) => {
                let names: Vec<String> = ops
                    .iter()
                    .flat_map(|o| o.paths())
                    .map(String::from)
                    .collect();
                let n = names.len();
                let mut sh: Vec<String> = names.into_iter().take(3).collect();
                if n > 3 {
                    sh.push(format!("+{} more", n - 3));
                }
                sh.join(", ")
            }
            Err(_) => "invalid patch".into(),
        }
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(text) = s(&input, "patch") else {
            return ToolOutput::err("patch is required");
        };
        let ops = match parse(text) {
            Ok(o) => o,
            Err(e) => return ToolOutput::err(e),
        };
        // Same guard as Edit: files being changed must have been read, and not changed since.
        for op in &ops {
            if let FileOp::Update { path, .. } | FileOp::Delete { path } = op {
                if let Err(e) = super::fs::check_fresh(ctx, &ctx.resolve(path)) {
                    return ToolOutput::err(e);
                }
            }
        }
        let planned = match plan(&ops, ctx) {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(format!("patch not applied (no files changed): {e}")),
        };
        // Write everything; on any failure put back what was already written.
        let mut done: Vec<&Planned> = vec![];
        let mut failure = None;
        for p in &planned {
            ctx.checkpoints.record(&p.path);
            let r = match &p.new {
                Some(content) => p
                    .path
                    .parent()
                    .map(std::fs::create_dir_all)
                    .unwrap_or(Ok(()))
                    .and_then(|_| std::fs::write(&p.path, content)),
                None => std::fs::remove_file(&p.path),
            };
            match r {
                Ok(()) => done.push(p),
                Err(e) => {
                    failure = Some(format!("{}: {e}", p.path.display()));
                    break;
                }
            }
        }
        if let Some(f) = failure {
            for p in done.into_iter().rev() {
                let _ = match &p.old {
                    Some(o) => std::fs::write(&p.path, o),
                    None => std::fs::remove_file(&p.path),
                };
            }
            return ToolOutput::err(format!("patch not applied (rolled back): {f}"));
        }
        for p in &planned {
            if p.new.is_some() {
                ctx.mark_read(&p.path);
            }
        }
        let (mut added, mut deleted, mut updated) = (0, 0, 0);
        for p in &planned {
            match (&p.old, &p.new) {
                (None, Some(_)) => added += 1,
                (Some(_), None) => deleted += 1,
                _ => updated += 1,
            }
        }
        let mut parts = vec![];
        if updated > 0 {
            parts.push(format!("{updated} updated"));
        }
        if added > 0 {
            parts.push(format!("{added} added"));
        }
        if deleted > 0 {
            parts.push(format!("{deleted} deleted"));
        }
        ToolOutput::ok(format!(
            "Applied patch ({})\n{}",
            parts.join(", "),
            render_diff(ctx, &planned, 6000)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(x: &[&str]) -> Vec<String> {
        x.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn envelope_parse_and_apply() {
        let p = "*** Begin Patch\n*** Update File: a.rs\n@@ fn add\n fn add(a: i32, b: i32) -> i32 {\n-    a - b\n+    a + b\n }\n*** Add File: b.txt\n+hello\n+\n+world\n*** Delete File: c.txt\n*** End Patch\n";
        let ops = parse(p).unwrap();
        assert_eq!(ops.len(), 3);
        let FileOp::Update { chunks, .. } = &ops[0] else {
            panic!()
        };
        assert_eq!(chunks[0].anchor.as_deref(), Some("fn add"));
        let src = "// x\nfn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n";
        let out = apply_chunks(src, chunks, "a.rs").unwrap();
        assert_eq!(out, "// x\nfn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n");
        assert_eq!(
            ops[1],
            FileOp::Add {
                path: "b.txt".into(),
                content: "hello\n\nworld\n".into()
            }
        );
    }

    #[test]
    fn unified_diff_and_whitespace_tolerance() {
        let p = "diff --git a/x.py b/x.py\n--- a/x.py\n+++ b/x.py\n@@ -1,3 +1,3 @@ def f\n def f():\n-    return 1\n+    return 2\n \n";
        let ops = parse(p).unwrap();
        let FileOp::Update {
            chunks,
            move_to,
            path,
        } = &ops[0]
        else {
            panic!()
        };
        assert_eq!(path, "x.py");
        assert!(move_to.is_none());
        // trailing spaces in the file still match; CRLF preserved
        let src = "def f():  \r\n    return 1\r\n\r\nprint(f())\r\n";
        let out = apply_chunks(src, chunks, "x.py").unwrap();
        assert_eq!(out, "def f():\r\n    return 2\r\n\r\nprint(f())\r\n");
    }

    #[test]
    fn mismatch_and_overlap_are_errors() {
        let c = Chunk {
            anchor: None,
            old: v(&["nope"]),
            new: v(&["x"]),
            eof: false,
        };
        assert!(apply_chunks("a\nb\n", &[c], "f")
            .unwrap_err()
            .contains("did not match"));
        let c1 = Chunk {
            anchor: None,
            old: v(&["a", "b"]),
            new: v(&["A", "B"]),
            eof: false,
        };
        let c2 = Chunk {
            anchor: None,
            old: v(&["b"]),
            new: v(&["Z"]),
            eof: false,
        };
        // second hunk searches after the first, finds nothing after, falls back to the start
        // and hits the overlap check
        assert!(apply_chunks("a\nb\n", &[c1, c2], "f").is_err());
        assert!(parse("just text").is_err());
    }

    #[test]
    fn repeated_context_uses_order_and_eof() {
        let src = "x\ny\nx\ny\n";
        let c = Chunk {
            anchor: None,
            old: v(&["x", "y"]),
            new: v(&["x", "Y"]),
            eof: true,
        };
        assert_eq!(apply_chunks(src, &[c], "f").unwrap(), "x\ny\nx\nY\n");
        let c1 = Chunk {
            anchor: None,
            old: v(&["x"]),
            new: v(&["1"]),
            eof: false,
        };
        let c2 = Chunk {
            anchor: None,
            old: v(&["x"]),
            new: v(&["2"]),
            eof: false,
        };
        assert_eq!(apply_chunks(src, &[c1, c2], "f").unwrap(), "1\ny\n2\ny\n");
    }
}
