//! `vmax login | logout | auth`: store API keys in the OS keychain (or a 0600 file when no
//! keychain is available), never in settings files or shell history. Keys are typed hidden,
//! checked against the provider before saving, and only ever shown masked.

use anyhow::{bail, Context, Result};
use std::io::{IsTerminal, Write};
use std::time::Duration;

use crate::term::{BOLD, CYAN, DIM, GREEN, RED, RESET, YELLOW};
use vmax_core::config::{self, ProviderConfig, ProviderKind, Settings};
use vmax_core::credentials::{self, KeySource};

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
    let home = config::vmax_home();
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
    let client = match vmax_core::net::client_builder()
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
            if let Some(h) = vmax_core::net::hint(&chain) {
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
        // `printf %s "$KEY" | vmax login anthropic` for scripts; never echoes.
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
        if src == KeySource::File && std::env::var_os("VMAX_NO_KEYCHAIN").is_none() {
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
                bail!("name the provider when piping a key: vmax login anthropic");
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

/// `vmax auth`: which keys are available and where each comes from (masked).
pub fn status() -> Result<i32> {
    let settings = user_settings();
    let (active, _) = Settings::provider_and_model(&settings.model);
    println!("{BOLD}API keys{RESET}  {DIM}(environment variables win over stored keys){RESET}");
    for (name, cfg) in &settings.providers {
        let state = credentials::resolve_cfg(name, cfg);
        if !vmax_core::providers::key_required(name, cfg)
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
            None if vmax_core::providers::key_required(name, cfg) => {
                format!("{DIM}not set — vmax login {name}{RESET}")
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

// ───────────────────────── V-max Server (`vmax login --server`) ─────────────────────────

/// The stored credential holding a terminal's V-max Server token.
pub const SERVER_CREDENTIAL: &str = "vmax-server";

fn settings_path() -> std::path::PathBuf {
    config::vmax_home().join("settings.json")
}

pub(crate) fn read_settings_json() -> Result<serde_json::Value> {
    let p = settings_path();
    let v: serde_json::Value = std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if !v.is_object() {
        bail!(
            "{} is not a JSON object; fix or remove it first",
            p.display()
        );
    }
    Ok(v)
}

pub(crate) fn write_settings_json(v: &serde_json::Value) -> Result<()> {
    let p = settings_path();
    std::fs::create_dir_all(config::vmax_home())?;
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(v)? + "\n")?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its whole length.
    #[cfg(unix)]
    if unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) } == 0 {
        let n = buf.iter().position(|b| *b == 0).unwrap_or(0);
        if n > 0 {
            return String::from_utf8_lossy(&buf[..n]).to_string();
        }
    }
    std::env::var("HOSTNAME").unwrap_or_else(|_| "this computer".into())
}

/// Sign this terminal in to a V-max Server: approve it in the browser, then model calls go
/// through the server (the company's keys, your budget). Your own stored keys are untouched.
pub async fn server_login(url: &str) -> Result<i32> {
    let url = url.trim().trim_end_matches('/').to_string();
    let local = url.starts_with("http://127.0.0.1") || url.starts_with("http://localhost");
    if !url.starts_with("https://") && !local {
        bail!("the server address must start with https://");
    }
    let client = vmax_core::net::client_builder()?
        .timeout(Duration::from_secs(30))
        .build()?;
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    let name = if user.is_empty() {
        hostname()
    } else {
        format!("{user} on {}", hostname())
    };
    let r = client
        .post(format!("{url}/api/cli/start"))
        .header("x-vmax", "1")
        .json(&serde_json::json!({"name": name}))
        .send()
        .await
        .with_context(|| format!("reaching {url} (is the server running?)"))?;
    if !r.status().is_success() {
        bail!("{url} answered {}: is it a V-max Server?", r.status());
    }
    let s: serde_json::Value = r.json().await?;
    let (code, poll, link) = (
        s["code"].as_str().unwrap_or(""),
        s["poll"].as_str().unwrap_or("").to_string(),
        s["url"].as_str().unwrap_or(""),
    );
    eprintln!(
        "Open this link in a browser where you're signed in to V-max, and allow this terminal:\n"
    );
    eprintln!("  {BOLD}{link}{RESET}\n");
    eprintln!("The page should show the code {BOLD}{CYAN}{code}{RESET}. Waiting…");
    crate::ops::open_browser(link);
    let deadline = std::time::Instant::now() + Duration::from_secs(600);
    let ok = loop {
        if std::time::Instant::now() > deadline {
            bail!("timed out waiting for approval; run the command again");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let Ok(r) = client
            .post(format!("{url}/api/cli/poll"))
            .header("x-vmax", "1")
            .json(&serde_json::json!({"poll": poll}))
            .send()
            .await
        else {
            continue;
        };
        let v: serde_json::Value = r.json().await.unwrap_or_default();
        match v["status"].as_str() {
            Some("ok") => break v,
            Some("denied") => bail!("the request was denied in the browser"),
            Some("expired") => bail!("the code expired; run the command again"),
            _ => {}
        }
    };
    let token = ok["token"].as_str().unwrap_or("");
    credentials::save(SERVER_CREDENTIAL, token)?;

    // Point the server's providers at its gateway; keep what they replace, to restore on logout.
    let mut v = read_settings_json()?;
    let mut replaced = v["server"]["replaced"].clone();
    if !replaced.is_object() {
        replaced = serde_json::json!({});
    }
    if !v["providers"].is_object() {
        v["providers"] = serde_json::json!({});
    }
    let mut names = vec![];
    for p in ok["providers"].as_array().into_iter().flatten() {
        let Some(n) = p["name"].as_str() else {
            continue;
        };
        let prev = &v["providers"][n];
        let ours = prev["credential"] == SERVER_CREDENTIAL;
        if !prev.is_null() && !ours && replaced.get(n).is_none() {
            replaced[n] = prev.clone();
        }
        let mut e = serde_json::json!({
            "kind": p["kind"], "base_url": format!("{url}/gw/{n}"), "credential": SERVER_CREDENTIAL,
        });
        if let Some(f) = p["max_tokens_field"].as_str() {
            e["max_tokens_field"] = serde_json::json!(f);
        }
        if p["send_reasoning"].as_bool() == Some(true) {
            e["send_reasoning"] = serde_json::json!(true);
        }
        v["providers"][n] = e;
        names.push(n.to_string());
    }
    if let Some(dm) = ok["default_model"].as_str() {
        let current = v["model"].as_str().unwrap_or("").to_string();
        let (prov, _) = Settings::provider_and_model(&current);
        if current.is_empty() || !names.contains(&prov) {
            v["model"] = serde_json::json!(dm);
        }
    }
    v["server"] = serde_json::json!({"url": url, "user": ok["user"], "replaced": replaced});
    write_settings_json(&v)?;
    let days = ok["expires_in"].as_i64().unwrap_or(0) / 86400;
    eprintln!(
        "{GREEN}✓{RESET} signed in to {url} as {BOLD}{}{RESET}. Model calls from this computer now go through the server ({}). Valid {days} days; `vmax logout --server` signs out.",
        ok["user"].as_str().unwrap_or(""),
        names.join(", ")
    );
    Ok(0)
}

/// Sign this terminal out of its V-max Server and restore the provider settings it replaced.
pub async fn server_logout() -> Result<i32> {
    let mut v = read_settings_json()?;
    let url = v["server"]["url"].as_str().map(String::from);
    if let (Some(url), Some((token, _))) = (&url, credentials::stored(SERVER_CREDENTIAL)) {
        // Revoke the token on the server too (best effort: it may be stopped).
        if let Ok(c) = vmax_core::net::client_builder()
            .and_then(|b| Ok(b.timeout(Duration::from_secs(10)).build()?))
        {
            let _ = c
                .post(format!("{url}/api/cli/logout"))
                .header("x-vmax", "1")
                .bearer_auth(&token)
                .send()
                .await;
        }
    }
    let replaced = v["server"]["replaced"].clone();
    if let Some(p) = v["providers"].as_object_mut() {
        p.retain(|_, e| e["credential"] != SERVER_CREDENTIAL);
        if let Some(r) = replaced.as_object() {
            for (k, e) in r {
                p.insert(k.clone(), e.clone());
            }
        }
    }
    if let Some(o) = v.as_object_mut() {
        o.remove("server");
    }
    write_settings_json(&v)?;
    let had = credentials::delete(SERVER_CREDENTIAL)?;
    match (url, had) {
        (Some(u), _) => eprintln!("signed out of {u}; your own provider settings are back"),
        (None, true) => eprintln!("removed the stored server sign-in"),
        (None, false) => eprintln!("this terminal is not signed in to a V-max Server"),
    }
    Ok(0)
}
