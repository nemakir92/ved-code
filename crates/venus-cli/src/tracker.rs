//! Per-agent bookkeeping shared by every front-end (full-screen UI, classic prompt, headless):
//! status, current activity, token use, cost and context size. Fed from the agent event stream.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use venus_core::config::Settings;
use venus_core::pricing;
use venus_core::types::{AgentEvent, Usage};

#[derive(Clone, Default, Debug)]
pub struct ThreadInfo {
    /// lead | teammate | subagent
    pub kind: String,
    /// running | idle | stopped | done
    pub status: String,
    pub activity: String,
    pub tokens: u64,
    pub cost: f64,
    /// Prompt size of the latest model call ≈ how full this agent's context is.
    pub last_input: u64,
    pub model: String,
}

#[derive(Default)]
struct Inner {
    threads: BTreeMap<String, ThreadInfo>,
    total: Usage,
    cost: f64,
    /// Some usage came from a model with no known price, so `cost` is a lower bound.
    unpriced: bool,
}

#[derive(Clone)]
pub struct Tracker {
    inner: Arc<Mutex<Inner>>,
    settings: Arc<Settings>,
}

impl Tracker {
    pub fn new(settings: Settings) -> Self {
        Self {
            inner: Arc::default(),
            settings: Arc::new(settings),
        }
    }

    pub fn on_event(&self, e: &AgentEvent) {
        let mut g = self.inner.lock().unwrap();
        let sub = || ThreadInfo {
            kind: "subagent".into(),
            status: "running".into(),
            ..Default::default()
        };
        match e {
            AgentEvent::AgentStatus {
                agent,
                status,
                detail,
            } => {
                let t = g.threads.entry(agent.clone()).or_default();
                t.kind = if agent == "main" {
                    "lead".into()
                } else {
                    "teammate".into()
                };
                t.status = status.clone();
                t.activity = detail.clone();
            }
            AgentEvent::ToolStart {
                agent, name, input, ..
            } => {
                let t = g.threads.entry(agent.clone()).or_insert_with(sub);
                t.activity = format!(
                    "{name}({})",
                    short_input(name, input)
                        .chars()
                        .take(50)
                        .collect::<String>()
                );
            }
            AgentEvent::Usage {
                agent,
                usage,
                model,
            } => {
                let price = pricing::lookup(&self.settings, model);
                let c = price.map(|p| pricing::cost(usage, &p)).unwrap_or(0.0);
                if price.is_none() {
                    g.unpriced = true;
                }
                g.total += *usage;
                g.cost += c;
                let t = g.threads.entry(agent.clone()).or_insert_with(sub);
                t.tokens += usage.input_tokens + usage.output_tokens;
                t.cost += c;
                t.last_input = usage.input_tokens;
                t.model = model.clone();
            }
            AgentEvent::TextDelta { agent, .. } => {
                let t = g.threads.entry(agent.clone()).or_insert_with(sub);
                if t.activity != "Writing" {
                    t.activity = "Writing".into();
                }
            }
            AgentEvent::Done { agent, .. } => {
                if let Some(t) = g.threads.get_mut(agent) {
                    if t.kind == "subagent" {
                        t.status = "done".into();
                    }
                }
            }
            _ => {}
        }
    }

    pub fn threads(&self) -> BTreeMap<String, ThreadInfo> {
        self.inner.lock().unwrap().threads.clone()
    }

    pub fn thread(&self, name: &str) -> Option<ThreadInfo> {
        self.inner.lock().unwrap().threads.get(name).cloned()
    }

    /// (total cost in USD, whether every call was priced)
    pub fn cost(&self) -> (f64, bool) {
        let g = self.inner.lock().unwrap();
        (g.cost, !g.unpriced)
    }

    pub fn total_usage(&self) -> Usage {
        self.inner.lock().unwrap().total
    }

    /// "$0.42", or "≥$0.42" when some model had no known price, or None when nothing was priced.
    pub fn cost_label(&self) -> Option<String> {
        let g = self.inner.lock().unwrap();
        if g.total.input_tokens + g.total.output_tokens == 0 {
            return Some(pricing::format_usd(0.0));
        }
        match (g.cost > 0.0, g.unpriced) {
            (_, false) => Some(pricing::format_usd(g.cost)),
            (true, true) => Some(format!("≥{}", pricing::format_usd(g.cost))),
            (false, true) => None,
        }
    }

    /// Fraction (0..1) of the context window used by `agent`'s latest request.
    pub fn context_fraction(&self, agent: &str, window: usize) -> Option<f64> {
        let t = self.thread(agent)?;
        (t.last_input > 0 && window > 0).then(|| t.last_input as f64 / window as f64)
    }

    /// Human-readable cost report for /cost.
    pub fn report(&self) -> String {
        let g = self.inner.lock().unwrap();
        let mut s = format!(
            "Session cost: {}{}\n",
            pricing::format_usd(g.cost),
            if g.unpriced {
                "  (some models have no known price — add them under \"pricing\" in settings.json)"
            } else {
                ""
            }
        );
        s += &format!(
            "Tokens: {} in ({} cached read, {} cache write) · {} out{}\n",
            fmt_tokens(g.total.input_tokens),
            fmt_tokens(g.total.cache_read_tokens),
            fmt_tokens(g.total.cache_write_tokens),
            fmt_tokens(g.total.output_tokens),
            if g.total.reasoning_tokens > 0 {
                format!(" ({} reasoning)", fmt_tokens(g.total.reasoning_tokens))
            } else {
                String::new()
            }
        );
        for (name, t) in &g.threads {
            if t.tokens == 0 {
                continue;
            }
            s += &format!(
                "  {name:<22} {:>8} tokens  {:>9}  {}\n",
                fmt_tokens(t.tokens),
                pricing::format_usd(t.cost),
                t.model
            );
        }
        s.trim_end().to_string()
    }
}

/// 1234 → "1.2k", 2_500_000 → "2.5M".
pub fn fmt_tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// A short, human description of a tool call's input ("cargo test", "src/main.rs").
pub fn short_input(name: &str, input: &serde_json::Value) -> String {
    let pick = |k: &str| input.get(k).and_then(|v| v.as_str()).map(|s| s.to_string());
    let s = match name {
        "Bash" => pick("command"),
        "Read" | "Write" | "Edit" => pick("file_path"),
        "Glob" | "Grep" => pick("pattern"),
        "WebFetch" => pick("url"),
        "WebSearch" => pick("query"),
        "Task" => pick("description"),
        "Skill" => pick("name"),
        "SpawnTeammate" | "StopTeammate" => pick("name"),
        "SendMessage" => pick("to").map(|t| format!("→ {t}")),
        "TeamTaskCreate" => pick("title"),
        "TodoWrite" => Some("updating todos".to_string()),
        "Check" => pick("command"),
        "Diagnostics" => input.get("files").and_then(|f| f.as_array()).map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        }),
        "Lsp" => Some(format!(
            "{} {}{}",
            pick("operation").unwrap_or_default(),
            pick("file_path").unwrap_or_default(),
            pick("symbol").map(|s| format!(" {s}")).unwrap_or_default()
        )),
        "Symbols" => pick("query").or(pick("path")),
        "Browser" => Some(match pick("action").as_deref() {
            Some("navigate") => format!("navigate {}", pick("url").unwrap_or_default()),
            Some(a @ ("click" | "type")) => format!(
                "{a} [{}]",
                input.get("ref").map(|r| r.to_string()).unwrap_or_default()
            ),
            Some("press") => format!("press {}", pick("key").unwrap_or_default()),
            Some(a) => a.to_string(),
            None => "snapshot".into(),
        }),
        "ApplyPatch" => {
            let p = pick("patch").unwrap_or_default();
            let files: Vec<&str> = p
                .lines()
                .filter_map(|l| {
                    l.strip_prefix("*** Update File: ")
                        .or_else(|| l.strip_prefix("*** Add File: "))
                        .or_else(|| l.strip_prefix("*** Delete File: "))
                        .or_else(|| l.strip_prefix("+++ b/"))
                })
                .collect();
            Some(if files.is_empty() {
                "patch".into()
            } else {
                files.join(", ")
            })
        }
        "MultiEdit" => pick("file_path"),
        "TeamTaskClaim" | "TeamTaskUpdate" => input.get("id").map(|i| {
            format!(
                "#{i}{}",
                pick("status")
                    .map(|s| format!(" → {s}"))
                    .unwrap_or_default()
            )
        }),
        _ => None,
    }
    .unwrap_or_else(|| input.to_string());
    s.chars().take(120).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_cost_context_and_threads() {
        let t = Tracker::new(Settings::default());
        t.on_event(&AgentEvent::Usage {
            agent: "main".into(),
            model: "anthropic/claude-sonnet-5-5".into(),
            usage: Usage {
                input_tokens: 50_000,
                output_tokens: 1_000,
                ..Default::default()
            },
        });
        // 50k * $2/M + 1k * $10/M = $0.11
        assert_eq!(t.cost_label().unwrap(), "$0.11");
        assert!((t.context_fraction("main", 200_000).unwrap() - 0.25).abs() < 1e-9);
        t.on_event(&AgentEvent::Usage {
            agent: "main:explore".into(),
            model: "openrouter/mystery/model".into(),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 10,
                ..Default::default()
            },
        });
        assert_eq!(t.cost_label().unwrap(), "≥$0.11");
        assert_eq!(t.threads()["main:explore"].kind, "subagent");
        assert_eq!(fmt_tokens(1_234), "1.2k");
    }
}
