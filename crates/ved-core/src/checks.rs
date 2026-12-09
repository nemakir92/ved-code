//! Automatic checks after edits: run the user's lint / type-check / test commands (sandboxed,
//! like the Bash tool) and turn failures into feedback the agent must address.

use globset::{Glob, GlobSetBuilder};
use serde_json::json;
use std::path::{Path, PathBuf};

use crate::config::{CheckConfig, CheckWhen};
use crate::security::secrets::redact;
use crate::tools::{Tool, ToolCtx};
use crate::types::AgentEvent;

pub struct CheckResult {
    pub name: String,
    pub command: String,
    pub ok: bool,
    pub output: String,
}

/// Checks of kind `when` that any of `edited` triggers.
pub fn select<'a>(
    checks: &'a [CheckConfig],
    when: CheckWhen,
    edited: &[PathBuf],
    root: &Path,
) -> Vec<&'a CheckConfig> {
    if edited.is_empty() {
        return vec![];
    }
    checks
        .iter()
        .filter(|c| c.when == when)
        .filter(|c| {
            if c.paths.is_empty() {
                return true;
            }
            let mut b = GlobSetBuilder::new();
            for p in &c.paths {
                if let Ok(g) = Glob::new(p) {
                    b.add(g);
                }
                // "*.rs" should also match in subdirectories.
                if !p.contains('/') {
                    if let Ok(g) = Glob::new(&format!("**/{p}")) {
                        b.add(g);
                    }
                }
            }
            let Ok(set) = b.build() else { return false };
            edited
                .iter()
                .any(|f| set.is_match(f.strip_prefix(root).unwrap_or(f)))
        })
        .collect()
}

/// Run checks one after another, reporting each as a "Check" tool call in the event stream.
pub async fn run(checks: &[&CheckConfig], ctx: &ToolCtx, agent: &str) -> Vec<CheckResult> {
    let bash = crate::tools::bash::BashTool;
    let mut out = vec![];
    for c in checks {
        if ctx.cancel.is_cancelled() {
            break;
        }
        let id = format!("check_{}", uuid::Uuid::new_v4().simple());
        let input = json!({"name": c.name, "command": c.command});
        (ctx.events)(AgentEvent::ToolStart {
            agent: agent.into(),
            id: id.clone(),
            name: "Check".into(),
            input: input.clone(),
        });
        let r = bash
            .call(
                json!({"command": c.command, "timeout_secs": c.timeout_secs.clamp(1, 1800)}),
                ctx,
            )
            .await;
        let (clean, _) = redact(&r.content);
        (ctx.events)(AgentEvent::ToolEnd {
            agent: agent.into(),
            id,
            name: "Check".into(),
            output: clean.clone(),
            is_error: r.is_error,
        });
        out.push(CheckResult {
            name: c.name.clone(),
            command: c.command.clone(),
            ok: !r.is_error,
            output: clean,
        });
    }
    out
}

/// Feedback for the agent about failed checks, or None if all passed.
pub fn feedback(results: &[CheckResult]) -> Option<String> {
    let failed: Vec<&CheckResult> = results.iter().filter(|r| !r.ok).collect();
    if failed.is_empty() {
        return None;
    }
    let mut s = String::new();
    for f in failed {
        s.push_str(&format!(
            "<check_failed name=\"{}\" command=\"{}\">\n{}\n</check_failed>\n",
            f.name,
            f.command,
            crate::tools::truncate_middle(&f.output, 8000)
        ));
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chk(name: &str, paths: &[&str], when: CheckWhen) -> CheckConfig {
        CheckConfig {
            name: name.into(),
            command: "true".into(),
            paths: paths.iter().map(|s| s.to_string()).collect(),
            when,
            timeout_secs: 10,
        }
    }

    #[test]
    fn selection_by_glob_and_phase() {
        let root = Path::new("/r");
        let checks = vec![
            chk("rs", &["*.rs"], CheckWhen::BeforeFinish),
            chk("web", &["web/**"], CheckWhen::BeforeFinish),
            chk("fast", &[], CheckWhen::AfterEdit),
        ];
        let edited = vec![PathBuf::from("/r/src/main.rs")];
        let names: Vec<&str> = select(&checks, CheckWhen::BeforeFinish, &edited, root)
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, vec!["rs"]);
        assert_eq!(
            select(&checks, CheckWhen::AfterEdit, &edited, root).len(),
            1
        );
        assert!(select(&checks, CheckWhen::BeforeFinish, &[], root).is_empty());
    }
}
