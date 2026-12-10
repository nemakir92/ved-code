//! `ved server`: Ved for a whole team on one machine.
//!
//! People sign in from a browser and chat with Ved as they would in VS Code. Each person gets a
//! sandboxed `ved serve` with a private workspace; model calls go through a gateway that holds
//! the API keys, so no key is ever inside a sandbox. Admins manage accounts, keys, budgets and
//! limits from `/admin`, and see usage in Ved Ops at `/admin/ops/`.
//!
//! Layout of the data folder (default `/var/lib/ved-server`, mode 0700):
//! * `server.json` — deployment settings (address, public URL, sandbox limits, providers)
//! * `ved.db` — accounts, sessions, invites, encrypted keys, spend ledger, admin log
//! * `master.key` — encrypts provider keys at rest (0600; or `VED_SERVER_MASTER_KEY`)
//! * `users/<id>/work` — the person's projects; `users/<id>/home` — their Ved home in the sandbox
//! * `policy.json` — the organisation policy given to every sandbox (read-only inside)

pub mod crypto;
pub mod db;
pub mod gateway;
pub mod runner;
mod web;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ved_core::config::{ProviderConfig, ProviderKind};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxCfg {
    /// "bwrap" (bubblewrap). "none" is for development and needs --allow-no-sandbox.
    pub driver: String,
    /// Memory limit per person (MiB), applied when the server has a delegated cgroup.
    pub memory_mb: u64,
    /// Process limit per person, applied the same way.
    pub max_processes: u64,
    /// Stop a person's sandbox after this long with no open tab and no activity.
    pub idle_minutes: u64,
    /// Extra host folders made visible read-only (e.g. "/opt/toolchains").
    pub extra_ro_binds: Vec<PathBuf>,
    /// Server environment variables copied into sandboxes when set (proxy and CA settings).
    /// Never put secrets here: everything in a sandbox is readable by the agent.
    pub pass_env: Vec<String>,
}

impl Default for SandboxCfg {
    fn default() -> Self {
        SandboxCfg {
            driver: "bwrap".into(),
            memory_mb: 4096,
            max_processes: 1024,
            idle_minutes: 30,
            extra_ro_binds: vec![],
            pass_env: [
                "HTTPS_PROXY",
                "HTTP_PROXY",
                "NO_PROXY",
                "https_proxy",
                "http_proxy",
                "no_proxy",
                "VED_CA_BUNDLE",
                "SSL_CERT_FILE",
            ]
            .map(String::from)
            .to_vec(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Address to listen on. Keep 127.0.0.1 and put a TLS reverse proxy (Caddy, nginx) in front.
    pub listen: String,
    /// The address people use, e.g. "https://ved.example.com". Used for links and for checking
    /// the Origin of browser requests; with https it also marks cookies Secure.
    pub public_url: Option<String>,
    /// Take the client address from X-Forwarded-For (only behind your own reverse proxy).
    pub trust_proxy: bool,
    /// Most people with a running sandbox at once.
    pub max_runners: usize,
    /// How long a sign-in lasts (hours).
    pub session_hours: i64,
    pub sandbox: SandboxCfg,
    /// Model providers the gateway can reach. Keys are set in the admin page (stored encrypted)
    /// or in the server's environment (`api_key_env`).
    pub providers: BTreeMap<String, ProviderConfig>,
    /// The ved binary run inside sandboxes (default: this one).
    pub ved_binary: Option<PathBuf>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        let providers = ved_core::config::Settings::default()
            .providers
            .into_iter()
            .filter(|(_, c)| c.kind != ProviderKind::Mock)
            .collect();
        ServerConfig {
            listen: "127.0.0.1:8080".into(),
            public_url: None,
            trust_proxy: false,
            max_runners: 150,
            session_hours: 12,
            sandbox: SandboxCfg::default(),
            providers,
            ved_binary: None,
        }
    }
}

impl ServerConfig {
    pub fn load(data: &Path) -> Result<ServerConfig> {
        let p = data.join("server.json");
        let t = std::fs::read_to_string(&p)
            .with_context(|| format!("reading {} (run `ved server init` first)", p.display()))?;
        serde_json::from_str(&t).with_context(|| format!("parsing {}", p.display()))
    }

    pub fn base_url(&self) -> String {
        self.public_url
            .clone()
            .unwrap_or_else(|| format!("http://{}", self.listen))
            .trim_end_matches('/')
            .to_string()
    }
}

/// Settings admins change at runtime (kept in the database).
#[derive(Debug, Clone, Serialize)]
pub struct RuntimeSettings {
    pub default_model: String,
    /// "org" (the organisation's keys) or "own" for new accounts.
    pub default_key_mode: String,
    /// Monthly limit on the organisation's keys per person; None = no limit.
    pub default_budget_usd: Option<f64>,
    pub allowed_modes: Vec<String>,
    /// Prefixes of "provider/model"; empty = any.
    pub allowed_models: Vec<String>,
    /// Managed settings given to every sandbox (see docs/admin.md).
    pub policy: Value,
}

pub fn default_policy() -> Value {
    json!({
        "permissions": {"disable_bypass": true},
        "disable": ["cloud", "daemon", "ops"],
        "disable_update_check": true,
        "disable_self_update": true
    })
}

pub struct AppState {
    pub cfg: ServerConfig,
    pub data: PathBuf,
    pub db: Arc<db::Db>,
    pub vault: crypto::Vault,
    pub runners: Arc<runner::Runners>,
    pub client: reqwest::Client,
    pub ved_bin: PathBuf,
    pub gateway_base: String,
    pub price_settings: ved_core::config::Settings,
    pub limiter: Mutex<HashMap<String, (u32, i64)>>,
    pub secure_cookies: bool,
    pub cgroups: bool,
}

impl AppState {
    pub fn runtime_settings(&self) -> RuntimeSettings {
        let g = |k: &str| self.db.setting(k);
        let strings = |v: Option<Value>, d: &[&str]| -> Vec<String> {
            v.and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(|| d.iter().map(|s| s.to_string()).collect())
        };
        RuntimeSettings {
            default_model: g("default_model")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_else(|| ved_core::config::Settings::default().model),
            default_key_mode: g("default_key_mode")
                .and_then(|v| v.as_str().map(String::from))
                .filter(|m| m == "org" || m == "own")
                .unwrap_or_else(|| "org".into()),
            default_budget_usd: match g("default_budget_usd") {
                Some(v) => v.as_f64(),
                None => Some(50.0),
            },
            allowed_modes: strings(g("allowed_modes"), &["default", "accept-edits", "plan"]),
            allowed_models: strings(g("allowed_models"), &[]),
            policy: g("policy")
                .filter(|v| v.is_object())
                .unwrap_or_else(default_policy),
        }
    }

    /// Provider settings for inside a sandbox: every provider points at the gateway.
    pub fn sandbox_providers(&self) -> Value {
        let mut m = serde_json::Map::new();
        for (name, c) in &self.cfg.providers {
            let mut p = json!({
                "kind": serde_json::to_value(&c.kind).unwrap_or(json!("openai")),
                "base_url": format!("{}/gw/{name}", self.gateway_base),
                "api_key_env": "VED_GATEWAY_TOKEN",
            });
            if let Some(f) = &c.max_tokens_field {
                p["max_tokens_field"] = json!(f);
            }
            if c.send_reasoning {
                p["send_reasoning"] = json!(true);
            }
            m.insert(name.clone(), p);
        }
        Value::Object(m)
    }

    pub async fn runner_for(&self, user: &db::User) -> Result<Arc<runner::Runner>> {
        let rs = self.runtime_settings();
        let providers = self.sandbox_providers();
        self.runners
            .ensure(
                user.id,
                &user.username,
                runner::Launch {
                    data: &self.data,
                    ved_bin: &self.ved_bin,
                    sandbox: &self.cfg.sandbox,
                    gateway_base: &self.gateway_base,
                    providers,
                    default_model: &rs.default_model,
                    policy_json: &rs.policy,
                    max_runners: self.cfg.max_runners,
                },
            )
            .await
    }

    pub fn link(&self, path: &str) -> String {
        format!("{}{path}", self.cfg.base_url())
    }
}

/// Create a one-time link to set a password (new account or reset). Valid for `hours`.
pub fn make_link(
    db: &db::Db,
    kind: &str,
    username: &str,
    role: &str,
    user_id: Option<i64>,
    by: i64,
    hours: i64,
) -> Result<String> {
    let t = crypto::token();
    db.add_invite(
        &crypto::token_hash(&t),
        kind,
        username,
        role,
        user_id,
        by,
        hours * 3600,
    )?;
    Ok(format!("/invite/{t}"))
}

// ───────────────────────────── command line ─────────────────────────────

#[derive(clap::Subcommand, Debug, Clone)]
pub enum ServerCmd {
    /// Create the data folder, configuration and a sign-up link for the first admin
    Init {
        /// Admin username
        #[arg(long, default_value = "admin")]
        admin: String,
        /// Public address, e.g. https://ved.example.com
        #[arg(long)]
        public_url: Option<String>,
        /// Address to listen on
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: String,
    },
    /// Run the server
    Start {
        /// Run sessions without a sandbox (development only; never on a shared machine)
        #[arg(long)]
        allow_no_sandbox: bool,
        /// Run as root anyway (sandboxes would then run as root too; not recommended)
        #[arg(long)]
        allow_root: bool,
    },
    /// Make a sign-up link for a new account
    AddUser {
        username: String,
        #[arg(long)]
        admin: bool,
    },
    /// Make a link that sets a new password
    ResetPassword { username: String },
    /// Store an organisation API key (read from stdin) for a provider
    SetKey { provider: String },
    /// Show accounts, keys and settings
    Status,
}

pub fn data_dir(arg: Option<PathBuf>) -> PathBuf {
    arg.or_else(|| std::env::var_os("VED_SERVER_DATA").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/var/lib/ved-server"))
}

fn open_db(data: &Path) -> Result<db::Db> {
    db::Db::open(&data.join("ved.db"))
}

pub async fn run(cmd: ServerCmd, data: PathBuf) -> Result<i32> {
    match cmd {
        ServerCmd::Init {
            admin,
            public_url,
            listen,
        } => {
            std::fs::create_dir_all(&data)
                .with_context(|| format!("creating {}", data.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700))?;
            }
            let cfg_path = data.join("server.json");
            let cfg = if cfg_path.exists() {
                println!("keeping the existing {}", cfg_path.display());
                ServerConfig::load(&data)?
            } else {
                let mut c = ServerConfig {
                    listen,
                    ..Default::default()
                };
                if let Some(u) = public_url {
                    let u = u.trim_end_matches('/').to_string();
                    if !u.starts_with("http://") && !u.starts_with("https://") {
                        bail!("--public-url must start with https:// (or http:// for testing)");
                    }
                    c.trust_proxy = u.starts_with("https://");
                    c.public_url = Some(u);
                }
                crypto::write_private(&cfg_path, serde_json::to_string_pretty(&c)?.as_bytes())?;
                println!("wrote {}", cfg_path.display());
                c
            };
            crypto::Vault::open(&data)?;
            let db = open_db(&data)?;
            if db.user_count()? > 0 {
                println!("accounts already exist; use `ved server add-user` or `reset-password`");
            } else {
                if !db::valid_username(&admin) {
                    bail!("bad admin username");
                }
                let l = make_link(&db, "invite", &admin, "admin", None, 0, 24)?;
                db.log("cli", "init", &admin, "");
                println!(
                    "\nOpen this link within 24 hours to set the password for '{admin}':\n  {}{l}\n",
                    cfg.base_url()
                );
            }
            println!(
                "Then start the server with: ved server start --data {}",
                data.display()
            );
            Ok(0)
        }
        ServerCmd::AddUser { username, admin } => {
            let cfg = ServerConfig::load(&data)?;
            let db = open_db(&data)?;
            if !db::valid_username(&username) {
                bail!("usernames use letters, digits and . _ - @");
            }
            if db.user_by_name(&username)?.is_some() {
                bail!("'{username}' already has an account; use `ved server reset-password`");
            }
            let role = if admin { "admin" } else { "member" };
            let l = make_link(&db, "invite", &username, role, None, 0, 72)?;
            db.log("cli", "invite", &username, role);
            println!(
                "Sign-up link for {username} (valid 3 days):\n  {}{l}",
                cfg.base_url()
            );
            Ok(0)
        }
        ServerCmd::ResetPassword { username } => {
            let cfg = ServerConfig::load(&data)?;
            let db = open_db(&data)?;
            let (u, _) = db
                .user_by_name(&username)?
                .ok_or_else(|| anyhow!("no account '{username}'"))?;
            let l = make_link(&db, "reset", &u.username, &u.role, Some(u.id), 0, 24)?;
            db.log("cli", "reset-password", &u.username, "");
            println!(
                "Password link for {} (valid 24 hours):\n  {}{l}",
                u.username,
                cfg.base_url()
            );
            Ok(0)
        }
        ServerCmd::SetKey { provider } => {
            let cfg = ServerConfig::load(&data)?;
            if !cfg.providers.contains_key(&provider) {
                bail!("unknown provider '{provider}' (see server.json)");
            }
            let db = open_db(&data)?;
            let vault = crypto::Vault::open(&data)?;
            eprintln!("Paste the {provider} API key and press Enter:");
            let key = if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                rpassword::read_password()?
            } else {
                let mut s = String::new();
                std::io::stdin().read_line(&mut s)?;
                s
            };
            let key = key.trim();
            if key.is_empty() || key.chars().any(char::is_whitespace) {
                bail!("that doesn't look like an API key");
            }
            let (n, c) = vault.seal(0, &provider, key)?;
            db.put_key(0, &provider, &n, &c, &crypto::hint(key))?;
            db.log("cli", "set-key", &provider, &crypto::hint(key));
            println!(
                "saved the organisation key for {provider} ({})",
                crypto::hint(key)
            );
            Ok(0)
        }
        ServerCmd::Status => {
            let cfg = ServerConfig::load(&data)?;
            let db = open_db(&data)?;
            println!("data:    {}", data.display());
            println!("address: {} (public: {})", cfg.listen, cfg.base_url());
            println!("sandbox: {}", cfg.sandbox.driver);
            let keys: Vec<String> = db
                .key_hints(0)?
                .iter()
                .map(|k| {
                    format!(
                        "{} {}",
                        k["provider"].as_str().unwrap_or(""),
                        k["hint"].as_str().unwrap_or("")
                    )
                })
                .collect();
            println!(
                "org keys: {}",
                if keys.is_empty() {
                    "none".into()
                } else {
                    keys.join(", ")
                }
            );
            for u in db.users()? {
                println!(
                    "  {:<24} {:<7} {:<8} keys:{}",
                    u.username,
                    u.role,
                    if u.active { "active" } else { "disabled" },
                    u.key_mode
                );
            }
            Ok(0)
        }
        ServerCmd::Start {
            allow_no_sandbox,
            allow_root,
        } => start(data, allow_no_sandbox, allow_root).await,
    }
}

async fn start(data: PathBuf, allow_no_sandbox: bool, allow_root: bool) -> Result<i32> {
    // SAFETY: geteuid has no preconditions.
    #[cfg(unix)]
    if unsafe { libc::geteuid() } == 0 && !allow_root {
        bail!(
            "don't run Ved Server as root: everyone's sandbox would run as root too and could read \
             root-only files. Create a system user (see docs/server.md) or pass --allow-root"
        );
    }
    let cfg = ServerConfig::load(&data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(&data)?.permissions().mode();
        if m & 0o077 != 0 {
            bail!(
                "{} is readable by other users (mode {:o}); run: chmod 700 {}",
                data.display(),
                m & 0o777,
                data.display()
            );
        }
    }
    match cfg.sandbox.driver.as_str() {
        "none" if !allow_no_sandbox => bail!(
            "sandbox.driver is \"none\": every person could read every other person's files. \
             Use \"bwrap\", or pass --allow-no-sandbox for a single-user test"
        ),
        "none" => eprintln!("warning: running WITHOUT a sandbox (development only)"),
        "bwrap" => {
            let ok = std::process::Command::new("bwrap")
                .args([
                    "--ro-bind",
                    "/",
                    "/",
                    "--unshare-pid",
                    "--dev",
                    "/dev",
                    "--proc",
                    "/proc",
                    "true",
                ])
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                bail!("bubblewrap doesn't work on this machine (install it with `apt install bubblewrap`; on Ubuntu 24.04 see docs/server.md about user namespaces)");
            }
        }
        d => bail!("unknown sandbox driver '{d}'"),
    }
    let ved_bin = match &cfg.ved_binary {
        Some(b) => b.clone(),
        None => std::env::current_exe()?,
    };
    let vault = crypto::Vault::open(&data)?;
    let db = Arc::new(open_db(&data)?);
    let cgroup = runner::cgroup_setup();
    let listener = tokio::net::TcpListener::bind(&cfg.listen)
        .await
        .with_context(|| format!("listening on {}", cfg.listen))?;
    let addr = listener.local_addr()?;
    let gw_ip = if addr.ip().is_unspecified() {
        "127.0.0.1".to_string()
    } else if addr.is_ipv6() {
        format!("[{}]", addr.ip())
    } else {
        addr.ip().to_string()
    };
    let secure = cfg
        .public_url
        .as_deref()
        .map(|u| u.starts_with("https://"))
        .unwrap_or(false);
    let st = Arc::new(AppState {
        gateway_base: format!("http://{gw_ip}:{}", addr.port()),
        runners: Arc::new(runner::Runners::new(cgroup.clone())),
        client: ved_core::net::client_builder()?
            .timeout(std::time::Duration::from_secs(900))
            .build()?,
        price_settings: ved_core::config::Settings::default(),
        limiter: Mutex::default(),
        secure_cookies: secure,
        cgroups: cgroup.is_some(),
        cfg,
        data,
        db,
        vault,
        ved_bin,
    });
    if !st.cgroups {
        eprintln!("note: no delegated cgroup, so per-person memory and process limits are off (run under systemd with Delegate=yes; see docs/server.md)");
    }
    let idle = (st.cfg.sandbox.idle_minutes.max(1) * 60) as i64;
    let reaper = st.runners.clone();
    tokio::spawn(async move {
        let mut t = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            t.tick().await;
            reaper.reap(idle);
        }
    });
    println!(
        "Ved Server listening on http://{addr}  (open {})",
        st.cfg.base_url()
    );
    let app = web::router(st.clone());
    let stopping = st.runners.clone();
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        #[cfg(unix)]
        {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("signal handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
        eprintln!("stopping…");
        for r in stopping.all() {
            r.stop();
        }
    })
    .await?;
    Ok(0)
}
