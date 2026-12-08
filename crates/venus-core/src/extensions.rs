//! Skills, custom slash commands, subagent definitions and plugins.
//!
//! Layout (each source is optional):
//!   ~/.venus/{skills/<name>/SKILL.md, commands/*.md, agents/*.md}
//!   ~/.venus/plugins/<plugin>/{plugin.json, skills/, commands/, agents/, hooks.json, mcp.json}
//!   <project>/.venus/{skills,commands,agents}   and   <project>/.claude/{skills,commands,agents} (compat)
//!
//! Markdown files may start with `---` frontmatter (`name`, `description`, `tools`, `model`).
//! Project-level extensions are prompt content only; they cannot add hooks or MCP servers.

use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::{venus_home, HookMatcher, McpServerConfig};

#[derive(Debug, Clone, Serialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub dir: PathBuf,
    pub body: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    pub body: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentDef {
    pub name: String,
    pub description: String,
    pub tools: Option<Vec<String>>,
    pub model: Option<String>,
    pub prompt: String,
}

#[derive(Debug, Default, Clone)]
pub struct Extensions {
    pub skills: Vec<Skill>,
    pub commands: Vec<CustomCommand>,
    pub agents: Vec<AgentDef>,
    pub plugin_hooks: BTreeMap<String, Vec<HookMatcher>>,
    pub plugin_mcp: BTreeMap<String, McpServerConfig>,
    pub plugins: Vec<String>,
}

pub fn parse_frontmatter(src: &str) -> (BTreeMap<String, String>, String) {
    let mut meta = BTreeMap::new();
    let s = src.trim_start_matches('\u{feff}');
    if let Some(rest) = s.strip_prefix("---") {
        if let Some(end) = rest.find("\n---") {
            for line in rest[..end].lines() {
                if let Some((k, v)) = line.split_once(':') {
                    meta.insert(k.trim().to_string(), v.trim().trim_matches('"').to_string());
                }
            }
            let body = rest[end + 4..]
                .trim_start_matches(['-', '\r', '\n'])
                .to_string();
            return (meta, body);
        }
    }
    (meta, s.to_string())
}

fn md_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().map(|x| x == "md").unwrap_or(false))
        .collect();
    v.sort();
    v
}

fn load_dir(ext: &mut Extensions, base: &Path, source: &str, prefix: &str) {
    if let Ok(rd) = std::fs::read_dir(base.join("skills")) {
        for e in rd.flatten() {
            let f = e.path().join("SKILL.md");
            if let Ok(src) = std::fs::read_to_string(&f) {
                let (m, body) = parse_frontmatter(&src);
                let name = format!(
                    "{prefix}{}",
                    m.get("name")
                        .cloned()
                        .unwrap_or_else(|| e.file_name().to_string_lossy().into())
                );
                ext.skills.retain(|s| s.name != name);
                ext.skills.push(Skill {
                    name,
                    description: m.get("description").cloned().unwrap_or_default(),
                    dir: e.path(),
                    body,
                });
            }
        }
    }
    for f in md_files(&base.join("commands")) {
        if let Ok(src) = std::fs::read_to_string(&f) {
            let (m, body) = parse_frontmatter(&src);
            let name = format!("{prefix}{}", f.file_stem().unwrap().to_string_lossy());
            ext.commands.retain(|c| c.name != name);
            ext.commands.push(CustomCommand {
                name,
                description: m.get("description").cloned().unwrap_or_default(),
                body,
                source: source.into(),
            });
        }
    }
    for f in md_files(&base.join("agents")) {
        if let Ok(src) = std::fs::read_to_string(&f) {
            let (m, body) = parse_frontmatter(&src);
            let name = format!(
                "{prefix}{}",
                m.get("name").cloned().unwrap_or_else(|| f
                    .file_stem()
                    .unwrap()
                    .to_string_lossy()
                    .into())
            );
            ext.agents.retain(|a| a.name != name);
            ext.agents.push(AgentDef {
                name,
                description: m.get("description").cloned().unwrap_or_default(),
                tools: m.get("tools").map(|t| {
                    t.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                }),
                model: m
                    .get("model")
                    .cloned()
                    .filter(|s| !s.is_empty() && s != "inherit"),
                prompt: body,
            });
        }
    }
}

pub fn load(project_root: &Path) -> Extensions {
    let mut ext = Extensions::default();
    let home = venus_home();
    // Plugins (user-level, therefore trusted).
    if let Ok(rd) = std::fs::read_dir(home.join("plugins")) {
        let mut dirs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for d in dirs {
            let name = d.file_name().unwrap().to_string_lossy().to_string();
            if d.join("DISABLED").exists() {
                continue;
            }
            load_dir(&mut ext, &d, &format!("plugin:{name}"), &format!("{name}:"));
            if let Some(h) = std::fs::read_to_string(d.join("hooks.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<BTreeMap<String, Vec<HookMatcher>>>(&s).ok())
            {
                for (k, v) in h {
                    ext.plugin_hooks.entry(k).or_default().extend(v);
                }
            }
            if let Some(m) = std::fs::read_to_string(d.join("mcp.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<BTreeMap<String, McpServerConfig>>(&s).ok())
            {
                ext.plugin_mcp.extend(m);
            }
            ext.plugins.push(name);
        }
    }
    load_dir(&mut ext, &home, "user", "");
    load_dir(&mut ext, &project_root.join(".claude"), "project", "");
    load_dir(
        &mut ext,
        &crate::config::project_config_dir(project_root),
        "project",
        "",
    );
    ext
}

/// Expand `$ARGUMENTS`, `$1`..`$9` in a command template.
pub fn expand_command(body: &str, args: &str) -> String {
    let mut out = body.replace("$ARGUMENTS", args);
    let parts: Vec<&str> = args.split_whitespace().collect();
    for i in (1..=9).rev() {
        out = out.replace(&format!("${i}"), parts.get(i - 1).copied().unwrap_or(""));
    }
    if !body.contains("$ARGUMENTS") && !args.is_empty() && !body.contains("$1") {
        out.push_str(&format!("\n\nArguments: {args}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frontmatter() {
        let (m, b) = parse_frontmatter("---\nname: x\ndescription: \"does y\"\n---\nbody here\n");
        assert_eq!(m["name"], "x");
        assert_eq!(m["description"], "does y");
        assert_eq!(b.trim(), "body here");
        assert_eq!(
            expand_command("fix $1 then $ARGUMENTS", "a b"),
            "fix a then a b"
        );
    }
}
