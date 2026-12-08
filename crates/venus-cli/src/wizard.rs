//! First-run setup: pick a provider and model, store the key securely, check the toolchain.
//! Runs automatically when an interactive session has no key for its model, or via `venus setup`.

use anyhow::Result;
use std::io::IsTerminal;
use std::time::Duration;

use crate::login::{choose, login_provider, prompt_line, user_settings};
use crate::term::{BOLD, CYAN, DIM, GREEN, RESET, YELLOW};
use venus_core::config::{self, Settings};
use venus_core::credentials;

const PROVIDERS: &[(&str, &str)] = &[
    ("anthropic", "Anthropic — Claude (recommended)"),
    ("openai", "OpenAI — GPT"),
    ("openrouter", "OpenRouter — many hosted models, one key"),
    ("ollama", "Ollama — local models, free, private"),
    ("lmstudio", "LM Studio — local models, free, private"),
];

pub fn models_for(provider: &str) -> Vec<(&'static str, &'static str)> {
    match provider {
        "anthropic" => vec![
            (
                "claude-sonnet-5-5",
                "Sonnet 5.5 — fast and capable, best value",
            ),
            ("claude-opus-5-5", "Opus 5.5 — strongest for hard problems"),
            ("claude-haiku-5-5", "Haiku 5.5 — quickest and cheapest"),
        ],
        "openai" => vec![
            ("gpt-5.5", "GPT-5.5 — flagship"),
            ("gpt-5.4", "GPT-5.4 — cheaper"),
        ],
        "openrouter" => vec![
            (
                "anthropic/claude-sonnet-5-5",
                "Claude Sonnet 5.5 via OpenRouter",
            ),
            ("openai/gpt-5.5", "GPT-5.5 via OpenRouter"),
        ],
        _ => vec![],
    }
}

/// Would an interactive session for this model start without a key? (Then offer the wizard.)
pub fn needs_setup(model_override: Option<&str>) -> bool {
    let s = user_settings();
    let spec = model_override.unwrap_or(&s.model).to_string();
    let (p, _) = Settings::provider_and_model(&spec);
    let Some(cfg) = s.providers.get(&p) else {
        return false;
    };
    venus_core::providers::key_required(&p, cfg)
        && credentials::resolve(&p, cfg.api_key_env.as_deref()).is_none()
}

/// Models a local OpenAI-compatible server reports.
async fn local_models(base: &str) -> Result<Vec<String>> {
    let c = venus_core::net::client_builder()?
        .timeout(Duration::from_secs(4))
        .build()?;
    let v: serde_json::Value = c
        .get(format!("{}/models", base.trim_end_matches('/')))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(v["data"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| m["id"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default())
}

/// Set "model" in ~/.venus/settings.json, keeping everything else in the file.
pub fn save_model(spec: &str) -> Result<()> {
    let home = config::venus_home();
    std::fs::create_dir_all(&home)?;
    let p = home.join("settings.json");
    let mut v: serde_json::Value = std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if !v.is_object() {
        anyhow::bail!(
            "{} is not a JSON object; fix or remove it first",
            p.display()
        );
    }
    v["model"] = serde_json::Value::String(spec.to_string());
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&v)? + "\n")?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

fn have(cmd: &str, arg: &str) -> bool {
    std::process::Command::new(cmd)
        .arg(arg)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Returns the model chosen (already saved), or None if the user backed out.
pub async fn run() -> Result<Option<String>> {
    if !std::io::stdin().is_terminal() {
        anyhow::bail!("setup is interactive; run it in a terminal (or use `venus login <provider>` with a piped key)");
    }
    eprintln!("\n{BOLD}Welcome to Venus Code{RESET} {DIM}— let's get you set up (about a minute).{RESET}\n");
    let settings = user_settings();
    let items: Vec<String> = PROVIDERS.iter().map(|(_, d)| d.to_string()).collect();
    let (provider, _) = PROVIDERS[choose("Which models do you want to use?", &items, 0)?];
    let cfg = settings.providers.get(provider).cloned();
    eprintln!();

    let spec = if cfg
        .as_ref()
        .map(|c| venus_core::providers::key_required(provider, c))
        .unwrap_or(false)
    {
        let has = cfg
            .as_ref()
            .and_then(|c| credentials::resolve(provider, c.api_key_env.as_deref()))
            .is_some();
        if has {
            eprintln!("{GREEN}✓{RESET} a {provider} key is already available");
        } else if !login_provider(provider, &settings).await? {
            eprintln!(
                "{YELLOW}No key saved. Run `venus login {provider}` when you have one.{RESET}"
            );
            return Ok(None);
        }
        eprintln!();
        let ms = models_for(provider);
        let labels: Vec<String> = ms.iter().map(|(_, d)| d.to_string()).collect();
        let (m, _) = ms[choose("Default model?", &labels, 0)?];
        format!("{provider}/{m}")
    } else {
        let base = cfg
            .as_ref()
            .and_then(|c| c.base_url.clone())
            .unwrap_or_default();
        eprint!("{DIM}looking for models at {base}…{RESET} ");
        match local_models(&base).await {
            Ok(ms) if !ms.is_empty() => {
                eprintln!("found {}", ms.len());
                let shown: Vec<String> = ms.iter().take(15).cloned().collect();
                let i = choose("Which model?", &shown, 0)?;
                format!("{provider}/{}", shown[i])
            }
            other => {
                eprintln!(
                    "{YELLOW}{}{RESET}",
                    match other {
                        Ok(_) => "the server is running but has no models".to_string(),
                        Err(_) => format!("nothing answered at {base}"),
                    }
                );
                if provider == "ollama" {
                    eprintln!("{DIM}Start it with `ollama serve`, then e.g. `ollama pull qwen2.5-coder:14b`.{RESET}");
                } else {
                    eprintln!(
                        "{DIM}Open LM Studio, load a model and start its local server.{RESET}"
                    );
                }
                let m = prompt_line("Model name to use (blank to cancel): ")?;
                if m.is_empty() {
                    return Ok(None);
                }
                format!("{provider}/{m}")
            }
        }
    };
    save_model(&spec)?;
    eprintln!("{GREEN}✓{RESET} default model set to {BOLD}{spec}{RESET} {DIM}(~/.venus/settings.json; change any time with /model or -m){RESET}\n");

    // Toolchain check.
    eprintln!("{BOLD}Checking your system{RESET}");
    let sandbox = venus_core::security::sandbox::detect();
    let sb_ok = !matches!(sandbox, venus_core::security::sandbox::SandboxKind::None);
    let row = |ok: bool, name: &str, msg: &str| {
        eprintln!(
            "  {} {name:<10} {DIM}{msg}{RESET}",
            if ok {
                format!("{GREEN}✓{RESET}")
            } else {
                format!("{YELLOW}!{RESET}")
            }
        )
    };
    row(
        sb_ok,
        "sandbox",
        &if sb_ok {
            format!("{sandbox:?} — shell commands run isolated")
        } else if cfg!(target_os = "linux") {
            "bubblewrap not found — install it: sudo apt install bubblewrap (or dnf/pacman)".into()
        } else {
            "no OS sandbox available — commands will ask before running".into()
        },
    );
    let git = have("git", "--version");
    row(
        git,
        "git",
        if git {
            "found"
        } else {
            "not found — checkpoints, worktrees and /commit need it"
        },
    );
    let rg = have("rg", "--version");
    row(
        rg,
        "ripgrep",
        if rg {
            "found — fast search"
        } else {
            "not found — search works, just slower"
        },
    );
    eprintln!("\n{DIM}Tip: in a project, run {RESET}{CYAN}/init{RESET}{DIM} so Venus learns how to build and test it.{RESET}\n");
    Ok(Some(spec))
}
