//! Deterministic lifecycle hooks. Configured in settings.json:
//!
//! ```json
//! "hooks": {
//!   "PreToolUse":  [{"matcher": "Bash", "hooks": [{"command": "./scripts/check-cmd.sh"}]}],
//!   "PostToolUse": [{"matcher": "Write|Edit", "hooks": [{"command": "cargo fmt"}]}],
//!   "Stop":        [{"hooks": [{"command": "cargo test -q"}]}]
//! }
//! ```
//! Events: SessionStart, UserPromptSubmit, PreToolUse, PostToolUse, Stop, SubagentStop, PreCompact.
//! Each hook gets a JSON payload on stdin. Exit 0 = continue (stdout becomes extra context for
//! SessionStart/UserPromptSubmit, or may be JSON `{"decision":"block"|"allow","reason":".."}`).
//! Exit 2 = block; stderr is fed back to the model. Other exit codes = non-blocking error.

use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

use crate::config::HookMatcher;

#[derive(Debug, Clone, PartialEq)]
pub enum HookOutcome {
    Continue {
        context: Option<String>,
    },
    /// Skip the permission prompt (PreToolUse only).
    Allow,
    Block(String),
}

pub struct Hooks {
    map: BTreeMap<String, Vec<HookMatcher>>,
    cwd: PathBuf,
    env: Vec<(String, String)>,
}

impl Hooks {
    pub fn new(
        map: BTreeMap<String, Vec<HookMatcher>>,
        cwd: PathBuf,
        env: Vec<(String, String)>,
    ) -> Self {
        Self { map, cwd, env }
    }

    pub fn has(&self, event: &str) -> bool {
        self.map.get(event).map(|v| !v.is_empty()).unwrap_or(false)
    }

    pub async fn run(&self, event: &str, tool: Option<&str>, mut payload: Value) -> HookOutcome {
        let Some(matchers) = self.map.get(event) else {
            return HookOutcome::Continue { context: None };
        };
        payload["hook_event_name"] = Value::String(event.into());
        payload["cwd"] = Value::String(self.cwd.display().to_string());
        let input = payload.to_string();
        let mut contexts = vec![];
        let mut allow = false;
        for m in matchers {
            if let Some(t) = tool {
                if !m.matcher.is_empty() {
                    let ok = Regex::new(&format!("^(?:{})$", m.matcher))
                        .map(|r| r.is_match(t))
                        .unwrap_or(false);
                    if !ok {
                        continue;
                    }
                }
            }
            for h in &m.hooks {
                let mut cmd = tokio::process::Command::new("/bin/sh");
                cmd.arg("-c")
                    .arg(&h.command)
                    .current_dir(&self.cwd)
                    .env_clear()
                    .envs(self.env.iter().cloned())
                    .env("VECTOR_PROJECT_DIR", &self.cwd)
                    .env("VECTOR_HOOK_EVENT", event)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                let Ok(mut child) = cmd.spawn() else {
                    contexts.push(format!("[hook '{}' failed to start]", h.command));
                    continue;
                };
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(input.as_bytes()).await;
                }
                let out = match tokio::time::timeout(
                    Duration::from_secs(h.timeout_secs),
                    child.wait_with_output(),
                )
                .await
                {
                    Ok(Ok(o)) => o,
                    Ok(Err(e)) => {
                        contexts.push(format!("[hook error: {e}]"));
                        continue;
                    }
                    Err(_) => {
                        contexts.push(format!("[hook '{}' timed out]", h.command));
                        continue;
                    }
                };
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                match out.status.code() {
                    Some(2) => {
                        return HookOutcome::Block(if stderr.is_empty() {
                            format!("blocked by {event} hook")
                        } else {
                            stderr
                        });
                    }
                    Some(0) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&stdout) {
                            match v["decision"].as_str() {
                                Some("block") => {
                                    return HookOutcome::Block(
                                        v["reason"]
                                            .as_str()
                                            .unwrap_or("blocked by hook")
                                            .to_string(),
                                    )
                                }
                                Some("allow") | Some("approve") => allow = true,
                                _ => {}
                            }
                            if let Some(c) = v["additional_context"].as_str() {
                                contexts.push(c.to_string());
                            }
                        } else if !stdout.is_empty() {
                            contexts.push(stdout);
                        }
                    }
                    _ => contexts.push(format!(
                        "[hook '{}' exited with {:?}: {}]",
                        h.command,
                        out.status.code(),
                        stderr
                    )),
                }
            }
        }
        if allow {
            return HookOutcome::Allow;
        }
        HookOutcome::Continue {
            context: if contexts.is_empty() {
                None
            } else {
                Some(contexts.join("\n"))
            },
        }
    }
}
