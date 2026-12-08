//! `venus login | logout | auth`: store API keys in the OS keychain (or a 0600 file when no
//! keychain is available), never in settings files or shell history. Keys are typed hidden,
//! checked against the provider before saving, and only ever shown masked.

use anyhow::{bail, Context, Result};
use std::io::{IsTerminal, Write};
use std::time::Duration;

use crate::term::{BOLD, CYAN, DIM, GREEN, RED, RESET, YELLOW};
use venus_core::config::{self, ProviderConfig, ProviderKind, Settings};
use venus_core::credentials::{self, KeySource};

/// Providers that take an API key, with where to get one.
pub const KEYED: &[(&str, &str, &str)] = &[
    (
        "anthropic",
        "Anthropic (Claude)",
        "https://console.anthropic.com/settings/keys",
    ),
    (
        "openai",
        "OpenAI (GPT)",
        "https://platform.openai.com/api-keys",
    ),
    (
        "openrouter",
        "OpenRouter (many models)",
        "https://openrouter.ai/settings/keys",
    ),
];

pub fn key_url(provider: &str) -> Option<&'static str> {
    KEYED
        .iter()
        .find(|(p, ..)| *p == provider)
        .map(|(_, _, u)| *u)
}

/// User + defaults (project settings can't redirect where keys are sent).
pub fn user_settings() -> Settings {
    let home = config::venus_home();
    config::load(&home, false)
        .map(|l| l.settings)
        .unwrap_or_default()
}

pub fn prompt_line(q: &str) -> Result<String> {
    eprint!("{q}");
    std::io::stderr().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(s.trim().to_string())
}

/// Numbered menu; returns the chosen index. Enter picks `default`.
pub fn choose(title: &str, items: &[String], default: usize) -> Result<usize> {
    eprintln!("{BOLD}{title}{RESET}");
    for (i, it) in items.iter().enumerate() {
        let mark = if i == default {
            format!("{CYAN}›{RESET}")
        } else {
            " ".into()
        };
        eprintln!(" {mark} {BOLD}{}{RESET}. {it}", i + 1);
    }
    loop {
        let a = prompt_line(&format!(
            "{DIM}choose 1-{} [{}]:{RESET} ",
            items.len(),
            default + 1
        ))?;
        if a.is_empty() {
            return Ok(default);
        }
        if let Ok(n) = a.parse::<usize>() {
            if (1..=items.len()).contains(&n) {
                return Ok(n - 1);
            }
        }
        eprintln!("{YELLOW}please type a number from the list{RESET}");
    }
}

pub enum Check {
    Valid,
    Invalid(String),
    /// Couldn't decide (network trouble, unexpected status).
    Unknown(String),
}

/// Ask the provider whether `key` works, by listing models (free, no tokens spent).
pub async fn verify(cfg: &ProviderConfig, key: &str) -> Check {
    let Some(base) = cfg.base_url.as_deref() else {
        return Check::Unknown("no base URL configured".into());
    };
    let base = base.trim_end_matches('/');
    let client = match venus_core::net::client_builder()
        .and_then(|b| Ok(b.timeout(Duration::from_secs(15)).build()?))
    {
        Ok(c) => c,
        Err(e) => return Check::Unknown(format!("{e:#}")),
    };
    let rb = match cfg.kind {
        ProviderKind::Anthropic => client
            .get(format!("{base}/v1/models?limit=1"))
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01"),
        _ => client.get(format!("{base}/models")).bearer_auth(key),
    };
    let rb = cfg
        .extra_headers
        .iter()
        .fold(rb, |rb, (k, v)| rb.header(k, v));
    match rb.send().await {
        Ok(r) if r.status().is_success() => {
            // OpenRouter's /models is public; check the key on its auth endpoint too.
            if base.contains("openrouter.ai") {
                if let Ok(r2) = client
                    .get(format!("{base}/key"))
                    .bearer_auth(key)
                    .send()
                    .await
                {
                    if r2.status() == 401 || r2.status() == 403 {
                        return Check::Invalid("the key was rejected (HTTP 401)".into());
                    }
                }
            }
            Check::Valid
        }
        Ok(r) if r.status() == 401 || r.status() == 403 => Check::Invalid(format!(
            "the key was rejected (HTTP {})",
            r.status().as_u16()
        )),
        Ok(r) => Check::Unknown(format!("unexpected HTTP {}", r.status().as_u16())),
        Err(e) => {
            let mut m = format!("{e}");
            let chain = format!("{:#}", anyhow::Error::new(e));
            if let Some(h) = venus_core::net::hint(&chain) {
                m += &format!(" — {h}");
            }
            Check::Unknown(m)
        }
    }
}

fn read_secret(prompt: &str) -> Result<String> {
    if std::io::stdin().is_terminal() {
        Ok(rpassword::prompt_password(prompt)?.trim().to_string())
    } else {
        // `printf %s "$KEY" | venus login anthropic` for scripts; never echoes.
        let mut s = String::new();
        std::io::stdin().read_line(&mut s)?;
        Ok(s.trim().to_string())
    }
}

fn where_label(src: KeySource) -> String {
    match src {
        KeySource::Keychain => "your system keychain".into(),
        KeySource::File => format!(
            "{} (readable only by you)",
            credentials::file_path().display()
        ),
        KeySource::Env => "the environment".into(),
    }
}

/// Interactive (or piped) key entry for one provider. Returns false if nothing was saved.
pub async fn login_provider(provider: &str, settings: &Settings) -> Result<bool> {
    let cfg = settings
        .providers
        .get(provider)
        .with_context(|| {
            format!(
                "unknown provider '{provider}'. Known: {}",
                settings
                    .providers
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?
        .clone();
    if cfg.kind == ProviderKind::Mock {
        bail!("the mock provider needs no key");
    }
    let interactive = std::io::stdin().is_terminal();
    if interactive {
        if let Some(u) = key_url(provider) {
            eprintln!("Create a key at {CYAN}{u}{RESET}");
        }
        if let Some((k, src)) = credentials::stored(provider) {
            eprintln!(
                "{DIM}A key is already stored ({} in {}); a new one replaces it.{RESET}",
                credentials::mask(&k),
                src.label()
            );
        }
    }
    let mut tries = 0;
    loop {
        tries += 1;
        let key = read_secret(&format!("Paste your {provider} API key (hidden): "))?;
        if key.is_empty() {
            eprintln!("{DIM}nothing entered — cancelled{RESET}");
            return Ok(false);
        }
        if key.chars().any(|c| c.is_whitespace() || c.is_control()) {
            eprintln!("{RED}That doesn't look like a key (it contains spaces). Try again.{RESET}");
            if !interactive || tries >= 3 {
                return Ok(false);
            }
            continue;
        }
        eprint!("{DIM}checking with {provider}…{RESET} ");
        let _ = std::io::stderr().flush();
        match verify(&cfg, &key).await {
            Check::Valid => eprintln!("{GREEN}✓ key works{RESET}"),
            Check::Invalid(m) => {
                eprintln!("{RED}✗ {m}{RESET}");
                if interactive && tries < 3 {
                    continue;
                }
                return Ok(false);
            }
            Check::Unknown(m) => {
                eprintln!("{YELLOW}couldn't verify: {m}{RESET}");
                if interactive && !prompt_line("Save it anyway? [y/N] ")?.eq_ignore_ascii_case("y")
                {
                    return Ok(false);
                }
            }
        }
        let src = credentials::save(provider, &key)?;
        eprintln!("Saved {} to {}.", credentials::mask(&key), where_label(src));
        if src == KeySource::File && std::env::var_os("VENUS_NO_KEYCHAIN").is_none() {
            eprintln!("{DIM}(no usable keychain found; on Linux desktops install gnome-keyring or KWallet to use one){RESET}");
        }
        if let Some(var) = &cfg.api_key_env {
            if std::env::var(var).map(|v| !v.is_empty()).unwrap_or(false) {
                eprintln!("{YELLOW}Note: {var} is set in your environment and takes precedence over the stored key.{RESET}");
            }
        }
        return Ok(true);
    }
}

pub async fn login(provider: Option<String>) -> Result<i32> {
    let settings = user_settings();
    let provider = match provider {
        Some(p) => p,
        None => {
            if !std::io::stdin().is_terminal() {
                bail!("name the provider when piping a key: venus login anthropic");
            }
            let items: Vec<String> = KEYED.iter().map(|(_, d, _)| d.to_string()).collect();
            let (p, ..) = KEYED[choose("Which provider?", &items, 0)?];
            p.to_string()
        }
    };
    Ok(if login_provider(&provider, &settings).await? {
        0
    } else {
        1
    })
}

pub fn logout(provider: Option<String>) -> Result<i32> {
    let targets: Vec<String> = match provider {
        Some(p) => vec![p],
        None => KEYED.iter().map(|(p, ..)| p.to_string()).collect(),
    };
    let mut any = false;
    for p in &targets {
        if credentials::delete(p)? {
            eprintln!("removed the stored {p} key");
            any = true;
        }
    }
    if !any {
        eprintln!("no stored keys to remove");
    }
    Ok(0)
}

/// `venus auth`: which keys are available and where each comes from (masked).
pub fn status() -> Result<i32> {
    let settings = user_settings();
    let (active, _) = Settings::provider_and_model(&settings.model);
    println!("{BOLD}API keys{RESET}  {DIM}(environment variables win over stored keys){RESET}");
    for (name, cfg) in &settings.providers {
        let state = credentials::resolve(name, cfg.api_key_env.as_deref());
        if !venus_core::providers::key_required(name, cfg)
            && cfg.api_key_env.is_none()
            && state.is_none()
        {
            continue;
        }
        let mark = if *name == active {
            format!("{CYAN}›{RESET}")
        } else {
            " ".into()
        };
        let state = match state {
            Some((k, src)) => format!(
                "{GREEN}✓{RESET} {} {DIM}from {}{RESET}",
                credentials::mask(&k),
                src.label()
            ),
            None if venus_core::providers::key_required(name, cfg) => {
                format!("{DIM}not set — venus login {name}{RESET}")
            }
            None => format!("{DIM}optional, not set{RESET}"),
        };
        println!(" {mark} {name:<11} {state}");
    }
    println!(
        "{DIM}stored keys: OS keychain, or {}{RESET}",
        credentials::file_path().display()
    );
    Ok(0)
}
