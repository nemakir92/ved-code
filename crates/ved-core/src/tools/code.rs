//! Code intelligence tools: `Lsp` (language-server queries) and `Symbols` (a fast symbol index
//! of the repository that needs no language server).

use async_trait::async_trait;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

use super::{s, Tool, ToolCtx, ToolOutput};
use crate::lsp::{self, format_diag, rel, symbol_kind};
use crate::security::paths::PathVerdict;
use crate::security::permissions::{Subject, ToolKind};

fn readable(ctx: &ToolCtx, p: &Path) -> bool {
    !matches!(ctx.perms.paths.check_read(p), PathVerdict::Deny(_))
}

/// UTF-16 column of `needle` in `line` (LSP positions count UTF-16 units by default).
fn utf16_col(line: &str, byte: usize) -> usize {
    line[..byte].encode_utf16().count()
}

pub struct LspTool;

#[async_trait]
impl Tool for LspTool {
    fn name(&self) -> String {
        "Lsp".into()
    }
    fn description(&self) -> String {
        "Ask the language server (rust-analyzer, pyright, typescript-language-server, gopls, clangd...) about code. \
         operations: diagnostics (compiler errors/warnings for file_path), definition / references / hover (for the \
         `symbol` text on `line` of file_path; line is 1-based), symbols (outline of file_path), workspace_symbols \
         (search `query` across the project; file_path picks the language). More precise than grep for \
         'where is this defined / who calls this / what type is this'."
            .into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{
            "operation":{"type":"string","enum":["diagnostics","definition","references","hover","symbols","workspace_symbols"]},
            "file_path":{"type":"string"},
            "line":{"type":"integer","description":"1-based line number"},
            "symbol":{"type":"string","description":"The identifier on that line to ask about"},
            "query":{"type":"string","description":"For workspace_symbols"}},
            "required":["operation","file_path"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::ReadOnly
    }
    fn concurrency_safe(&self) -> bool {
        true
    }
    fn subject(&self, input: &Value, ctx: &ToolCtx) -> Subject {
        Subject::Path(ctx.resolve(s(input, "file_path").unwrap_or(".")))
    }
    fn summarize(&self, input: &Value) -> String {
        format!(
            "{} {}{}",
            s(input, "operation").unwrap_or(""),
            s(input, "file_path").unwrap_or(""),
            s(input, "symbol")
                .or(s(input, "query"))
                .map(|x| format!(" {x}"))
                .unwrap_or_default()
        )
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(mgr) = ctx.lsp.clone() else {
            return ToolOutput::err("language servers are off here (settings \"lsp\": false, or inside a worktree subagent); use Grep / Symbols");
        };
        let op = s(&input, "operation").unwrap_or("");
        let path = ctx.resolve(s(&input, "file_path").unwrap_or(""));
        if !path.is_file() {
            return ToolOutput::err(format!("{} is not a file", path.display()));
        }
        let server = match mgr.get(&path).await {
            Ok(s) => s,
            Err(e) => return ToolOutput::err(format!("{e}")),
        };
        let version = match server.sync(&path).await {
            Ok(v) => v,
            Err(e) => return ToolOutput::err(format!("language server: {e}")),
        };
        let root = mgr.root().to_path_buf();
        let doc = json!({"uri": lsp::uri(&path)});
        let pos = || -> Result<Value, String> {
            let n = input
                .get("line")
                .and_then(|v| v.as_u64())
                .ok_or("line is required")? as usize;
            let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
            let line = text
                .lines()
                .nth(n.saturating_sub(1))
                .ok_or(format!("the file has fewer than {n} lines"))?;
            let byte = match s(&input, "symbol") {
                Some(sym) => line
                    .find(sym)
                    .ok_or(format!("`{sym}` is not on line {n}: {line}"))?,
                None => line.len() - line.trim_start().len(),
            };
            Ok(json!({"line": n - 1, "character": utf16_col(line, byte)}))
        };
        let result = match op {
            "diagnostics" => {
                let d = server
                    .diagnostics(
                        &path,
                        version,
                        std::time::Duration::from_millis(ctx.settings.lsp_wait_ms.max(3000)),
                    )
                    .await;
                if d.is_empty() {
                    return ToolOutput::ok(format!(
                        "No diagnostics for {} ({}).",
                        rel(&root, &path),
                        server.name
                    ));
                }
                return ToolOutput::ok(
                    d.iter()
                        .take(100)
                        .map(|x| format_diag(&root, &path, x))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            "definition" | "references" | "hover" => {
                let p = match pos() {
                    Ok(p) => p,
                    Err(e) => return ToolOutput::err(e),
                };
                let mut params = json!({"textDocument": doc, "position": p});
                let method = match op {
                    "definition" => "textDocument/definition",
                    "references" => {
                        params["context"] = json!({"includeDeclaration": true});
                        "textDocument/references"
                    }
                    _ => "textDocument/hover",
                };
                server.request(method, params).await
            }
            "symbols" => {
                server
                    .request("textDocument/documentSymbol", json!({"textDocument": doc}))
                    .await
            }
            "workspace_symbols" => {
                server
                    .request(
                        "workspace/symbol",
                        json!({"query": s(&input, "query").unwrap_or("")}),
                    )
                    .await
            }
            _ => return ToolOutput::err("unknown operation"),
        };
        let v = match result {
            Ok(v) => v,
            Err(e) => return ToolOutput::err(format!("{e}")),
        };
        ToolOutput::ok(render(op, &v, &root, ctx))
    }
}

fn locations(v: &Value) -> Vec<(PathBuf, i64, i64)> {
    let arr = match v {
        Value::Array(a) => a.clone(),
        Value::Null => vec![],
        o => vec![o.clone()],
    };
    arr.iter()
        .filter_map(|l| {
            let uri = l["uri"].as_str().or(l["targetUri"].as_str())?;
            let r = if l["range"].is_object() {
                &l["range"]
            } else {
                &l["targetSelectionRange"]
            };
            Some((
                lsp::path_of(uri),
                r["start"]["line"].as_i64().unwrap_or(0) + 1,
                r["start"]["character"].as_i64().unwrap_or(0) + 1,
            ))
        })
        .collect()
}

fn render(op: &str, v: &Value, root: &Path, ctx: &ToolCtx) -> String {
    match op {
        "definition" | "references" => {
            let locs = locations(v);
            if locs.is_empty() {
                return "No results.".into();
            }
            let mut files: HashMap<PathBuf, Vec<String>> = HashMap::new();
            let mut out = vec![];
            for (p, line, col) in locs.iter().take(150) {
                let text = if readable(ctx, p) {
                    let lines = files.entry(p.clone()).or_insert_with(|| {
                        std::fs::read_to_string(p)
                            .unwrap_or_default()
                            .lines()
                            .map(String::from)
                            .collect()
                    });
                    lines
                        .get(*line as usize - 1)
                        .map(|l| l.trim().to_string())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                out.push(format!(
                    "{}:{line}:{col}  {}",
                    rel(root, p),
                    crate::providers::truncate(&text, 160)
                ));
            }
            if locs.len() > 150 {
                out.push(format!("… {} more", locs.len() - 150));
            }
            out.join("\n")
        }
        "hover" => {
            let c = &v["contents"];
            let text = match c {
                Value::String(s) => s.clone(),
                Value::Object(o) => o
                    .get("value")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                Value::Array(a) => a
                    .iter()
                    .map(|x| {
                        x.as_str()
                            .map(String::from)
                            .unwrap_or_else(|| x["value"].as_str().unwrap_or("").to_string())
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            if text.trim().is_empty() {
                "No hover information.".into()
            } else {
                crate::tools::truncate_middle(text.trim(), 6000)
            }
        }
        "symbols" => {
            let mut out = vec![];
            fn walk(v: &Value, depth: usize, out: &mut Vec<String>) {
                for s in v.as_array().into_iter().flatten() {
                    let line = s["selectionRange"]["start"]["line"]
                        .as_i64()
                        .or(s["location"]["range"]["start"]["line"].as_i64())
                        .unwrap_or(0)
                        + 1;
                    out.push(format!(
                        "{}{} {}  (line {line})",
                        "  ".repeat(depth),
                        symbol_kind(s["kind"].as_i64().unwrap_or(0)),
                        s["name"].as_str().unwrap_or("")
                    ));
                    if out.len() < 400 {
                        walk(&s["children"], depth + 1, out);
                    }
                }
            }
            walk(v, 0, &mut out);
            if out.is_empty() {
                "No symbols.".into()
            } else {
                out.join("\n")
            }
        }
        _ => {
            let mut out = vec![];
            for s in v.as_array().into_iter().flatten().take(100) {
                let (p, line, _) = locations(&s["location"])
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                out.push(format!(
                    "{} {} — {}:{line}",
                    symbol_kind(s["kind"].as_i64().unwrap_or(0)),
                    s["name"].as_str().unwrap_or(""),
                    rel(root, &p)
                ));
            }
            if out.is_empty() {
                "No results.".into()
            } else {
                out.join("\n")
            }
        }
    }
}

// ───────────────────────────── Symbols: a regex index of the repository ─────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct Sym {
    pub kind: &'static str,
    pub name: String,
    pub line: usize,
}

struct Lang {
    exts: &'static [&'static str],
    rules: Vec<(Regex, &'static str)>,
}

static LANGS: LazyLock<Vec<Lang>> = LazyLock::new(|| {
    let r = |p: &str| Regex::new(p).unwrap();
    vec![
        Lang {
            exts: &["rs"],
            rules: vec![
                (
                    r(
                        r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+\S+\s+)?fn\s+([A-Za-z_]\w*)",
                    ),
                    "fn",
                ),
                (
                    r(r"^\s*(?:pub(?:\([^)]*\))?\s+)?struct\s+([A-Za-z_]\w*)"),
                    "struct",
                ),
                (
                    r(r"^\s*(?:pub(?:\([^)]*\))?\s+)?enum\s+([A-Za-z_]\w*)"),
                    "enum",
                ),
                (
                    r(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?trait\s+([A-Za-z_]\w*)"),
                    "trait",
                ),
                (
                    r(r"^\s*(?:pub(?:\([^)]*\))?\s+)?type\s+([A-Za-z_]\w*)"),
                    "type",
                ),
                (
                    r(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_]\w*)"),
                    "mod",
                ),
                (
                    r(
                        r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const|static)\s+(?:mut\s+)?([A-Z_][A-Z0-9_]*)\s*:",
                    ),
                    "const",
                ),
                (r(r"^\s*macro_rules!\s+([A-Za-z_]\w*)"), "macro"),
                (
                    r(r"^\s*impl(?:<[^>]*>)?\s+(?:[\w:<>, ]+\s+for\s+)?([A-Za-z_][\w:]*)"),
                    "impl",
                ),
            ],
        },
        Lang {
            exts: &["py", "pyi"],
            rules: vec![
                (r(r"^\s*(?:async\s+)?def\s+([A-Za-z_]\w*)"), "def"),
                (r(r"^\s*class\s+([A-Za-z_]\w*)"), "class"),
            ],
        },
        Lang {
            exts: &["ts", "tsx", "js", "jsx", "mjs", "cjs"],
            rules: vec![
                (
                    r(
                        r"^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?function\*?\s+([A-Za-z_$][\w$]*)",
                    ),
                    "function",
                ),
                (
                    r(
                        r"^\s*(?:export\s+)?(?:default\s+)?(?:abstract\s+)?class\s+([A-Za-z_$][\w$]*)",
                    ),
                    "class",
                ),
                (
                    r(r"^\s*(?:export\s+)?interface\s+([A-Za-z_$][\w$]*)"),
                    "interface",
                ),
                (
                    r(r"^\s*(?:export\s+)?type\s+([A-Za-z_$][\w$]*)\s*[=<]"),
                    "type",
                ),
                (
                    r(r"^\s*(?:export\s+)?(?:const\s+)?enum\s+([A-Za-z_$][\w$]*)"),
                    "enum",
                ),
                (
                    r(
                        r"^\s*(?:export\s+)?const\s+([A-Za-z_$][\w$]*)\s*=\s*(?:async\s+)?(?:\([^)]*\)|[A-Za-z_$][\w$]*)\s*=>",
                    ),
                    "function",
                ),
            ],
        },
        Lang {
            exts: &["go"],
            rules: vec![
                (r(r"^func\s+(?:\([^)]*\)\s*)?([A-Za-z_]\w*)"), "func"),
                (r(r"^type\s+([A-Za-z_]\w*)"), "type"),
            ],
        },
        Lang {
            exts: &["java", "kt", "cs", "scala", "swift"],
            rules: vec![
                (
                    r(
                        r"^\s*(?:[\w@]+\s+)*(?:class|interface|enum|record|struct|object|protocol)\s+([A-Za-z_]\w*)",
                    ),
                    "class",
                ),
                (
                    r(
                        r"^\s*(?:(?:public|private|protected|internal|static|final|abstract|override|async|suspend|open)\s+)+[\w<>\[\],? ]*?\s*(?:fun\s+|func\s+)?([A-Za-z_]\w*)\s*\(",
                    ),
                    "method",
                ),
                (r(r"^\s*(?:fun|func)\s+([A-Za-z_]\w*)"), "function"),
            ],
        },
        Lang {
            exts: &["c", "h", "cc", "cpp", "cxx", "hpp", "hh"],
            rules: vec![
                (
                    r(r"^\s*(?:typedef\s+)?(?:class|struct|enum|union|namespace)\s+([A-Za-z_]\w*)"),
                    "type",
                ),
                (
                    r(
                        r"^[A-Za-z_][\w\s\*&:<>,]*?\b([A-Za-z_]\w*)\s*\([^;]*\)\s*(?:const\s*)?\{?\s*$",
                    ),
                    "function",
                ),
            ],
        },
        Lang {
            exts: &["rb"],
            rules: vec![
                (r(r"^\s*def\s+(?:self\.)?([A-Za-z_]\w*[?!=]?)"), "def"),
                (r(r"^\s*(?:class|module)\s+([A-Z]\w*)"), "class"),
            ],
        },
    ]
});

const NOT_FUNCS: &[&str] = &[
    "if", "for", "while", "switch", "return", "catch", "sizeof", "else",
];

pub fn extract(path: &Path, text: &str) -> Vec<Sym> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let Some(lang) = LANGS.iter().find(|l| l.exts.contains(&ext.as_str())) else {
        return vec![];
    };
    let mut out = vec![];
    for (i, line) in text.lines().enumerate() {
        if line.len() > 400 {
            continue;
        }
        for (re, kind) in &lang.rules {
            if let Some(c) = re.captures(line) {
                let name = c.get(1).map(|m| m.as_str()).unwrap_or("");
                if !name.is_empty() && !NOT_FUNCS.contains(&name) {
                    out.push(Sym {
                        kind,
                        name: name.to_string(),
                        line: i + 1,
                    });
                }
                break;
            }
        }
    }
    out
}

type Index = HashMap<PathBuf, (Option<SystemTime>, Vec<Sym>)>;

#[derive(Default)]
pub struct SymbolsTool {
    cache: Mutex<Index>,
}

impl SymbolsTool {
    fn scan(&self, base: &Path, ctx: &ToolCtx) -> Vec<(PathBuf, Sym)> {
        let mut files = vec![];
        if base.is_file() {
            files.push(base.to_path_buf());
        } else {
            for e in ignore::WalkBuilder::new(base)
                .hidden(true)
                .build()
                .flatten()
            {
                if files.len() >= 20_000 {
                    break;
                }
                let p = e.path();
                if e.file_type().map(|t| t.is_file()).unwrap_or(false)
                    && p.extension()
                        .and_then(|x| x.to_str())
                        .map(|x| LANGS.iter().any(|l| l.exts.contains(&x)))
                        .unwrap_or(false)
                {
                    files.push(p.to_path_buf());
                }
            }
        }
        let mut cache = self.cache.lock().unwrap();
        let mut out = vec![];
        for f in files {
            if !readable(ctx, &f) {
                continue;
            }
            let meta = std::fs::metadata(&f).ok();
            if meta.as_ref().map(|m| m.len() > 1_000_000).unwrap_or(true) {
                continue;
            }
            let mtime = meta.and_then(|m| m.modified().ok());
            let syms = match cache.get(&f) {
                Some((t, s)) if *t == mtime && mtime.is_some() => s.clone(),
                _ => {
                    let s = std::fs::read_to_string(&f)
                        .map(|t| extract(&f, &t))
                        .unwrap_or_default();
                    cache.insert(f.clone(), (mtime, s.clone()));
                    s
                }
            };
            out.extend(syms.into_iter().map(|s| (f.clone(), s)));
        }
        out
    }
}

#[async_trait]
impl Tool for SymbolsTool {
    fn name(&self) -> String {
        "Symbols".into()
    }
    fn description(&self) -> String {
        "Find where functions, types, classes and modules are defined, from a fast index of the repository \
         (Rust, Python, TS/JS, Go, Java/Kotlin/C#, C/C++, Ruby). With `query`: definitions whose name contains it \
         (case-insensitive; exact matches first). Without: an outline of `path` (a file or directory). \
         Use it to get oriented and to jump to definitions; use Lsp for precise references and types."
            .into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{
            "query":{"type":"string"},
            "path":{"type":"string","description":"File or directory to search (default: the project)"},
            "kind":{"type":"string","description":"Only this kind, e.g. fn, struct, class, def, function, interface"}}})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::ReadOnly
    }
    fn concurrency_safe(&self) -> bool {
        true
    }
    fn subject(&self, input: &Value, ctx: &ToolCtx) -> Subject {
        Subject::Path(ctx.resolve(s(input, "path").unwrap_or(".")))
    }
    fn summarize(&self, input: &Value) -> String {
        s(input, "query")
            .or(s(input, "path"))
            .unwrap_or("outline")
            .into()
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let base = ctx.resolve(s(&input, "path").unwrap_or("."));
        let q = s(&input, "query").map(|q| q.to_lowercase());
        let kind = s(&input, "kind").map(String::from);
        let all = self.scan(&base, ctx);
        let mut hits: Vec<&(PathBuf, Sym)> = all
            .iter()
            .filter(|(_, s)| kind.as_deref().map(|k| s.kind == k).unwrap_or(true))
            .filter(|(_, s)| {
                q.as_deref()
                    .map(|q| s.name.to_lowercase().contains(q))
                    .unwrap_or(true)
            })
            .collect();
        if let Some(q) = &q {
            hits.sort_by_key(|(p, s)| {
                (
                    s.name.to_lowercase() != *q,
                    s.kind == "impl",
                    p.components().count(),
                )
            });
        }
        if hits.is_empty() {
            return ToolOutput::ok(format!(
                "No definitions found{}.",
                q.map(|q| format!(" matching '{q}'")).unwrap_or_default()
            ));
        }
        let limit = 300;
        let mut out: Vec<String> = hits
            .iter()
            .take(limit)
            .map(|(p, s)| format!("{}:{}  {} {}", rel(&ctx.cwd, p), s.line, s.kind, s.name))
            .collect();
        if hits.len() > limit {
            out.push(format!(
                "… {} more (narrow with query, path or kind)",
                hits.len() - limit
            ));
        }
        ToolOutput::ok(out.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_common_languages() {
        let rs = "pub struct Foo;\nimpl Display for Foo {\n    pub(crate) async fn run(&self) {}\n}\nconst MAX: usize = 3;\n";
        let names: Vec<(&str, String)> = extract(Path::new("a.rs"), rs)
            .into_iter()
            .map(|s| (s.kind, s.name))
            .collect();
        assert_eq!(
            names,
            vec![
                ("struct", "Foo".into()),
                ("impl", "Foo".into()),
                ("fn", "run".into()),
                ("const", "MAX".into())
            ]
        );
        let py = "class A:\n    async def go(self):\n        pass\n";
        assert_eq!(extract(Path::new("a.py"), py).len(), 2);
        let ts = "export default async function main() {}\nexport const add = (a, b) => a + b;\nexport interface X {}\n";
        assert_eq!(
            extract(Path::new("a.ts"), ts)
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            vec!["main", "add", "X"]
        );
        let go = "func (s *Srv) Handle(w http.ResponseWriter) {}\ntype Srv struct{}\n";
        assert_eq!(
            extract(Path::new("a.go"), go)
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Handle", "Srv"]
        );
        let c = "int main(int argc, char **argv) {\n  if (x) {\n";
        assert_eq!(
            extract(Path::new("a.c"), c)
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            vec!["main"]
        );
    }
}
