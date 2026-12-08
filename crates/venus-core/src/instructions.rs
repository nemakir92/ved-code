//! Repo-level instruction files and persistent cross-session memory.
//!
//! Loaded (outermost first): ~/.venus/VENUS.md, then for each directory from the project root
//! down to the cwd: VENUS.md, AGENTS.md, CLAUDE.md, .venus/VENUS.md, VENUS.local.md.
//! Memory: ~/.venus/projects/<project>/memory.md (agent-writable via the Memory tool / `#` notes).

use std::path::{Path, PathBuf};

use crate::config::venus_home;

const FILES: &[&str] = &[
    "VENUS.md",
    "AGENTS.md",
    "CLAUDE.md",
    ".venus/VENUS.md",
    "VENUS.local.md",
    // Pre-rename names, still read so existing repos keep their instructions.
    "VECTOR.md",
    ".vector/VECTOR.md",
    "VECTOR.local.md",
];
const MAX_EACH: usize = 40_000;

fn read_capped(p: &Path) -> Option<String> {
    let s = std::fs::read_to_string(p).ok()?;
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    Some(if s.len() > MAX_EACH {
        format!("{}\n[... truncated]", &s[..s.floor_char_boundary(MAX_EACH)])
    } else {
        s.to_string()
    })
}

pub fn instruction_files(project_root: &Path, cwd: &Path) -> Vec<(PathBuf, String)> {
    let mut out = vec![];
    let user = [
        venus_home().join("VENUS.md"),
        venus_home().join("VECTOR.md"),
    ]
    .into_iter()
    .find(|p| p.exists())
    .unwrap_or_else(|| venus_home().join("VENUS.md"));
    if let Some(s) = read_capped(&user) {
        out.push((user, s));
    }
    let mut dirs = vec![];
    let mut cur = Some(cwd);
    while let Some(d) = cur {
        dirs.push(d.to_path_buf());
        if d == project_root {
            break;
        }
        cur = d.parent();
    }
    dirs.reverse();
    for d in dirs {
        for f in FILES {
            let p = d.join(f);
            if let Some(s) = read_capped(&p) {
                out.push((p, s));
            }
        }
    }
    out
}

pub fn memory_path(project_dir: &Path) -> PathBuf {
    project_dir.join("memory.md")
}

pub fn read_memory(project_dir: &Path) -> Option<String> {
    let user = read_capped(&venus_home().join("memory.md"));
    let proj = read_capped(&memory_path(project_dir));
    match (user, proj) {
        (None, None) => None,
        (u, p) => Some(
            [
                u.map(|s| format!("## User memory\n{s}")),
                p.map(|s| format!("## Project memory\n{s}")),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n\n"),
        ),
    }
}

pub fn append_memory(project_dir: &Path, note: &str) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(project_dir)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(memory_path(project_dir))?;
    writeln!(
        f,
        "- {} ({})",
        note.trim().replace('\n', " "),
        chrono::Local::now().format("%Y-%m-%d")
    )
}
