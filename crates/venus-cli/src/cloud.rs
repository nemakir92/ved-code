//! `venus cloud run`: delegate a task to a disposable container and get the result back as a git
//! branch (and optionally a pull request).
//!
//! * The container gets a fresh clone of your repository (HEAD plus uncommitted tracked changes),
//!   the venus binary and a settings file — never your API keys.
//! * Model calls go through a proxy on this machine that checks a per-run token, allows only the
//!   provider's completion endpoint, adds your real key and enforces a request budget.
//! * Inside the container the agent runs in bypass mode (the container is the sandbox). When it is
//!   done, its work is committed on `venus/cloud-<id>` and fetched into your repository.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::term::{BOLD, CYAN, DIM, GREEN, RED, RESET, YELLOW};
use venus_core::config::{ProviderConfig, ProviderKind, Settings};

pub struct Opts {
    pub task: String,
    pub repo: Option<PathBuf>,
    pub model: Option<String>,
    pub image: Option<String>,
    pub engine: Option<String>,
    pub pr: bool,
    pub keep: bool,
    pub max_turns: usize,
    pub max_requests: u64,
    pub venus_binary: Option<PathBuf>,
}

// ───────────────────────────── the model proxy ─────────────────────────────

pub struct Proxy {
    pub addr: std::net::SocketAddr,
    pub token: String,
    pub requests: Arc<AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Upstream {
    kind: ProviderKind,
    url: String,
    key: Option<String>,
    extra: Vec<(String, String)>,
}

async fn read_request(
    s: &mut tokio::net::TcpStream,
) -> Result<(String, String, Vec<(String, String)>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(8192);
    let head_end;
    loop {
        let mut chunk = [0u8; 8192];
        let n = s.read(&mut chunk).await?;
        if n == 0 {
            bail!("connection closed");
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            head_end = i;
            break;
        }
        if buf.len() > 64 * 1024 {
            bail!("request head too large");
        }
    }
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| {
            l.split_once(':')
                .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
        })
        .collect();
    let len: usize = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    if len > 64 * 1024 * 1024 {
        bail!("request body too large");
    }
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let mut chunk = vec![0u8; (len - body.len()).min(65536)];
        let n = s.read(&mut chunk).await?;
        if n == 0 {
            bail!("connection closed mid-body");
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Ok((method, path, headers, body))
}

async fn respond(s: &mut tokio::net::TcpStream, code: u16, msg: &str) {
    let body =
        json!({"type": "error", "error": {"type": "proxy_error", "message": msg}}).to_string();
    let _ = s
        .write_all(
            format!(
                "HTTP/1.1 {code} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await;
}

async fn handle(
    mut s: tokio::net::TcpStream,
    up: Arc<Upstream>,
    token: Arc<String>,
    count: Arc<AtomicU64>,
    budget: u64,
    client: reqwest::Client,
) {
    let Ok((method, path, headers, body)) = read_request(&mut s).await else {
        return;
    };
    let h = |k: &str| {
        headers
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    };
    let presented = h("x-api-key")
        .map(String::from)
        .or_else(|| {
            h("authorization")
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(String::from)
        })
        .unwrap_or_default();
    let ok = presented.len() == token.len()
        && presented
            .bytes()
            .zip(token.bytes())
            .fold(0u8, |a, (x, y)| a | (x ^ y))
            == 0;
    if !ok {
        return respond(&mut s, 401, "bad proxy token").await;
    }
    let allowed = method == "POST"
        && match up.kind {
            ProviderKind::Anthropic => path.split('?').next() == Some("/v1/messages"),
            _ => path
                .split('?')
                .next()
                .map(|p| p.ends_with("/chat/completions"))
                .unwrap_or(false),
        };
    if !allowed {
        return respond(
            &mut s,
            403,
            "only the model completion endpoint is reachable through this proxy",
        )
        .await;
    }
    if count.fetch_add(1, Ordering::SeqCst) >= budget {
        return respond(&mut s, 429, "request budget for this cloud run is used up").await;
    }
    let mut rb = client.post(&up.url).body(body);
    for k in [
        "content-type",
        "accept",
        "anthropic-version",
        "anthropic-beta",
    ] {
        if let Some(v) = h(k) {
            rb = rb.header(k, v);
        }
    }
    if let Some(k) = &up.key {
        rb = match up.kind {
            ProviderKind::Anthropic => rb.header("x-api-key", k),
            _ => rb.bearer_auth(k),
        };
    }
    for (k, v) in &up.extra {
        rb = rb.header(k, v);
    }
    let mut resp = match rb.send().await {
        Ok(r) => r,
        Err(e) => {
            return respond(
                &mut s,
                502,
                &format!("upstream: {}", venus_core::net::error_chain(&e)),
            )
            .await
        }
    };
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {ct}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n",
        resp.status().as_u16(),
        resp.status().canonical_reason().unwrap_or("")
    );
    if let Some(ra) = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
    {
        head.push_str(&format!("Retry-After: {ra}\r\n"));
    }
    head.push_str("\r\n");
    if s.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    while let Ok(Some(chunk)) = resp.chunk().await {
        let frame = [
            format!("{:x}\r\n", chunk.len()).into_bytes(),
            chunk.to_vec(),
            b"\r\n".to_vec(),
        ]
        .concat();
        if s.write_all(&frame).await.is_err() {
            return;
        }
    }
    let _ = s.write_all(b"0\r\n\r\n").await;
    let _ = s.flush().await;
}

/// Start the proxy for `provider` on `bind`.
pub async fn start_proxy(
    settings: &Settings,
    provider: &str,
    bind: std::net::IpAddr,
    budget: u64,
) -> Result<Proxy> {
    let cfg: ProviderConfig = settings
        .providers
        .get(provider)
        .cloned()
        .ok_or_else(|| anyhow!("unknown provider '{provider}'"))?;
    if cfg.kind == ProviderKind::Mock {
        bail!("the mock provider can't be used for cloud runs");
    }
    let base = cfg
        .base_url
        .clone()
        .ok_or_else(|| anyhow!("provider '{provider}' has no base_url"))?;
    let base = base.trim_end_matches('/').to_string();
    let url = match cfg.kind {
        ProviderKind::Anthropic => format!("{base}/v1/messages"),
        _ => format!("{base}/chat/completions"),
    };
    let key =
        venus_core::credentials::resolve(provider, cfg.api_key_env.as_deref()).map(|(k, _)| k);
    if key.is_none() && venus_core::providers::key_required(provider, &cfg) {
        bail!("no API key for '{provider}': run `venus login {provider}`");
    }
    let up = Arc::new(Upstream {
        kind: cfg.kind.clone(),
        url,
        key,
        extra: cfg.extra_headers.clone().into_iter().collect(),
    });
    let token = Arc::new(format!(
        "vct-{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    ));
    let listener = tokio::net::TcpListener::bind((bind, 0)).await?;
    let addr = listener.local_addr()?;
    let requests = Arc::new(AtomicU64::new(0));
    let client = venus_core::net::client_builder()?
        .timeout(std::time::Duration::from_secs(900))
        .build()?;
    let (t, c) = (token.clone(), requests.clone());
    let task = tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(handle(
                s,
                up.clone(),
                t.clone(),
                c.clone(),
                budget,
                client.clone(),
            ));
        }
    });
    Ok(Proxy {
        addr,
        token: token.to_string(),
        requests,
        task,
    })
}

// ───────────────────────────── containers ─────────────────────────────

async fn run(cmd: &str, args: &[&str], cwd: Option<&Path>) -> Result<String> {
    let mut c = tokio::process::Command::new(cmd);
    c.args(args).stdin(Stdio::null());
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    let o = c.output().await.with_context(|| format!("running {cmd}"))?;
    if !o.status.success() {
        bail!(
            "{cmd} {}: {}",
            args.iter().take(3).cloned().collect::<Vec<_>>().join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&o.stdout).to_string())
}

fn engine(pref: Option<&str>) -> Result<String> {
    let found = |b: &str| {
        std::process::Command::new(b)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    if let Some(p) = pref {
        if found(p) {
            return Ok(p.into());
        }
        bail!("{p} is not installed");
    }
    for e in ["docker", "podman"] {
        if found(e) {
            return Ok(e.into());
        }
    }
    bail!("cloud runs need Docker or Podman (or a remote engine via DOCKER_HOST)")
}

/// Where the proxy must listen so containers can reach it, and the host name they use for it.
async fn proxy_bind(engine: &str) -> (std::net::IpAddr, String) {
    let lo: std::net::IpAddr = [127, 0, 0, 1].into();
    if cfg!(target_os = "linux") && engine == "docker" {
        if let Ok(gw) = run(
            "docker",
            &[
                "network",
                "inspect",
                "bridge",
                "-f",
                "{{(index .IPAM.Config 0).Gateway}}",
            ],
            None,
        )
        .await
        {
            if let Ok(ip) = gw.trim().parse() {
                return (ip, "host.docker.internal".into());
            }
        }
    }
    // Docker Desktop / Podman machine forward host.*.internal to the host's loopback.
    (
        lo,
        if engine == "podman" {
            "host.containers.internal".into()
        } else {
            "host.docker.internal".into()
        },
    )
}

fn short(s: &str, n: usize) -> String {
    let one = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if one.chars().count() > n {
        format!("{}…", one.chars().take(n).collect::<String>())
    } else {
        one.to_string()
    }
}

pub async fn run_cloud(o: Opts) -> Result<i32> {
    let repo = std::fs::canonicalize(o.repo.clone().unwrap_or(std::env::current_dir()?))?;
    let root = PathBuf::from(
        run("git", &["rev-parse", "--show-toplevel"], Some(&repo))
            .await
            .context("cloud runs work on a git repository")?
            .trim(),
    );
    let settings = venus_core::config::load(&root, false)?.settings;
    let spec = o.model.clone().unwrap_or(settings.model.clone());
    let (provider, model) = Settings::provider_and_model(&spec);
    let pcfg = settings
        .providers
        .get(&provider)
        .cloned()
        .ok_or_else(|| anyhow!("unknown provider '{provider}'"))?;
    let eng = engine(o.engine.as_deref())?;
    let image = o
        .image
        .clone()
        .unwrap_or_else(|| "buildpack-deps:bookworm".into());
    let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
    let branch = format!("venus/cloud-{id}");
    let name = format!("venus-cloud-{id}");
    let out_dir = venus_core::config::venus_home().join("cloud").join(&id);
    std::fs::create_dir_all(&out_dir)?;
    eprintln!("{BOLD}venus cloud{RESET} {id} · {eng} · {image} · {spec}");

    // Snapshot of the work: HEAD as a bundle, uncommitted tracked changes as a patch.
    let bundle = out_dir.join("in.bundle");
    run(
        "git",
        &["bundle", "create", &bundle.display().to_string(), "HEAD"],
        Some(&root),
    )
    .await?;
    let wip = run("git", &["diff", "HEAD", "--binary"], Some(&root)).await?;
    let untracked = run(
        "git",
        &["ls-files", "--others", "--exclude-standard"],
        Some(&root),
    )
    .await?;
    if !untracked.trim().is_empty() {
        eprintln!("{YELLOW}note: {} untracked file(s) are not sent (commit or `git add -N` them to include){RESET}", untracked.lines().count());
    }
    std::fs::write(out_dir.join("wip.patch"), &wip)?;

    // The binary that runs inside: this one when the container can execute it.
    let bin = match &o.venus_binary {
        Some(b) => b.clone(),
        None if cfg!(target_os = "linux") => std::env::current_exe()?,
        None => bail!("on this OS, pass --venus-binary with a Linux build of venus (from the GitHub release) for the container"),
    };

    let (bind, host_name) = proxy_bind(&eng).await;
    let proxy = start_proxy(&settings, &provider, bind, o.max_requests).await?;
    let port = proxy.addr.port();
    let base = match pcfg.kind {
        ProviderKind::Anthropic => format!("http://{host_name}:{port}"),
        _ => format!("http://{host_name}:{port}/v1"),
    };
    let kind = match pcfg.kind {
        ProviderKind::Anthropic => "anthropic",
        _ => "openai",
    };
    let mut prov = json!({"kind": kind, "base_url": base, "api_key_env": "VENUS_PROXY_TOKEN"});
    if let Some(f) = &pcfg.max_tokens_field {
        prov["max_tokens_field"] = json!(f);
    }
    let csettings = json!({
        "model": format!("cloud/{model}"),
        "small_model": "none",
        "providers": {"cloud": prov},
        "update_check": false,
        "lsp": true,
        "checks": settings.checks,
    });
    std::fs::write(
        out_dir.join("settings.json"),
        serde_json::to_string_pretty(&csettings)?,
    )?;

    let cleanup = |eng: String, name: String, keep: bool| async move {
        if !keep {
            let _ = run(&eng, &["rm", "-f", &name], None).await;
        }
    };

    let mut args: Vec<String> = vec!["run".into(), "-d".into(), "--name".into(), name.clone()];
    if host_name == "host.docker.internal" && cfg!(target_os = "linux") {
        args.extend([
            "--add-host".into(),
            "host.docker.internal:host-gateway".into(),
        ]);
    }
    args.extend([
        "-e".into(),
        format!("VENUS_PROXY_TOKEN={}", proxy.token),
        "-e".into(),
        "VENUS_HOME=/root/.venus".into(),
        "-e".into(),
        "VENUS_NO_KEYCHAIN=1".into(),
        "--entrypoint".into(),
        "sleep".into(),
        image.clone(),
        "infinity".into(),
    ]);
    let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    run(&eng, &a, None)
        .await
        .context("starting the container")?;

    let result: Result<(bool, String)> = async {
        let cp = |src: PathBuf, dst: String| {
            let (eng, name) = (eng.clone(), name.clone());
            async move { run(&eng, &["cp", &src.display().to_string(), &format!("{name}:{dst}")], None).await }
        };
        run(&eng, &["exec", &name, "mkdir", "-p", "/root/.venus", "/opt/venus"], None).await?;
        cp(bin.clone(), "/opt/venus/venus".into()).await?;
        cp(bundle.clone(), "/opt/venus/in.bundle".into()).await?;
        cp(out_dir.join("wip.patch"), "/opt/venus/wip.patch".into()).await?;
        cp(out_dir.join("settings.json"), "/root/.venus/settings.json".into()).await?;
        let prep = format!(
            "set -e; git config --global user.email venus@cloud; git config --global user.name 'Venus Code'; \
             git config --global init.defaultBranch main; git clone -q /opt/venus/in.bundle /work; cd /work; \
             git checkout -q -b {branch}; if [ -s /opt/venus/wip.patch ]; then git apply --whitespace=nowarn /opt/venus/wip.patch; fi"
        );
        run(&eng, &["exec", &name, "sh", "-c", &prep], None).await.context("preparing the workspace in the container")?;
        eprintln!("{DIM}workspace ready on {branch}; running the agent…{RESET}");

        let mut child = tokio::process::Command::new(&eng)
            .args(["exec", "-w", "/work", &name, "/opt/venus/venus", "-p", &o.task, "--output-format", "stream-json",
                   "--permission-mode", "bypass", "--dangerously-skip-sandbox", "--no-session-persistence",
                   "--max-turns", &o.max_turns.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut transcript = std::fs::File::create(out_dir.join("transcript.jsonl"))?;
        let mut final_ok = false;
        let mut final_text = String::new();
        while let Some(l) = lines.next_line().await? {
            use std::io::Write;
            let _ = writeln!(transcript, "{l}");
            let Ok(v) = serde_json::from_str::<Value>(&l) else { continue };
            match v["type"].as_str().unwrap_or("") {
                "tool_start" => eprintln!("  {CYAN}⏺{RESET} {} {DIM}{}{RESET}", v["name"].as_str().unwrap_or(""), short(&crate::tracker::short_input(v["name"].as_str().unwrap_or(""), &v["input"]), 80)),
                "assistant_text" => eprintln!("  {DIM}{}{RESET}", short(v["text"].as_str().unwrap_or(""), 110)),
                "permission_denied" => eprintln!("  {RED}✗ {}: {}{RESET}", v["tool"].as_str().unwrap_or(""), v["reason"].as_str().unwrap_or("")),
                "result" => {
                    final_ok = !v["is_error"].as_bool().unwrap_or(true);
                    final_text = v["result"].as_str().unwrap_or("").to_string();
                }
                _ => {}
            }
        }
        let st = child.wait().await?;
        if final_text.is_empty() {
            let mut e = String::new();
            if let Some(mut se) = child.stderr.take() {
                let _ = se.read_to_string(&mut e).await;
            }
            final_text = format!("the agent exited ({st}) without a result: {}", e.trim());
        }
        Ok((final_ok, final_text))
    }
    .await;

    let (ok, text) = match result {
        Ok(r) => r,
        Err(e) => {
            cleanup(eng.clone(), name.clone(), o.keep).await;
            return Err(e);
        }
    };
    std::fs::write(out_dir.join("result.md"), &text)?;

    // Bring the work back as a branch.
    let collect = format!(
        "set -e; cd /work; git add -A; git diff --cached --quiet || git commit -q -m {}; git bundle create /opt/venus/out.bundle {branch} >/dev/null 2>&1",
        shell_quote(&format!("venus cloud: {}", short(&o.task, 60)))
    );
    let fetched = async {
        run(&eng, &["exec", &name, "sh", "-c", &collect], None).await?;
        let ob = out_dir.join("out.bundle");
        run(
            &eng,
            &[
                "cp",
                &format!("{name}:/opt/venus/out.bundle"),
                &ob.display().to_string(),
            ],
            None,
        )
        .await?;
        run(
            "git",
            &[
                "fetch",
                "-q",
                &ob.display().to_string(),
                &format!("{branch}:{branch}"),
            ],
            Some(&root),
        )
        .await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    cleanup(eng.clone(), name.clone(), o.keep).await;
    let used = proxy.requests.load(Ordering::SeqCst);
    drop(proxy);
    fetched.context("bringing the result back")?;

    let base_rev = run("git", &["rev-parse", "HEAD"], Some(&root))
        .await?
        .trim()
        .to_string();
    let stat = run(
        "git",
        &["diff", "--stat", &format!("{base_rev}...{branch}")],
        Some(&root),
    )
    .await
    .unwrap_or_default();
    eprintln!(
        "\n{} {BOLD}{branch}{RESET} {DIM}({used} model requests · transcript in {}){RESET}",
        if ok {
            format!("{GREEN}✓{RESET}")
        } else {
            format!("{RED}✗{RESET}")
        },
        out_dir.display()
    );
    if stat.trim().is_empty() {
        eprintln!("{YELLOW}no file changes{RESET}");
    } else {
        eprintln!("{}", stat.trim_end());
    }
    println!("{text}");
    if o.pr && !stat.trim().is_empty() {
        run("git", &["push", "-q", "-u", "origin", &branch], Some(&root))
            .await
            .context("pushing the branch")?;
        let title = format!("venus: {}", short(&o.task, 70));
        let body = format!("{text}\n\n---\nCreated by `venus cloud run` ({id}).");
        let url = run(
            "gh",
            &[
                "pr", "create", "--head", &branch, "--title", &title, "--body", &body,
            ],
            Some(&root),
        )
        .await
        .context("creating the pull request (needs the gh CLI)")?;
        eprintln!("{GREEN}pull request:{RESET} {}", url.trim());
    } else if !stat.trim().is_empty() {
        eprintln!("{DIM}review: git diff ...{branch}   merge: git merge {branch}   PR: venus cloud pr {branch}{RESET}");
    }
    Ok(if ok { 0 } else { 1 })
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Open a PR for a branch an earlier cloud run brought back.
pub async fn pr(branch: &str) -> Result<i32> {
    let root = PathBuf::from(
        run("git", &["rev-parse", "--show-toplevel"], None)
            .await?
            .trim(),
    );
    run("git", &["push", "-q", "-u", "origin", branch], Some(&root)).await?;
    let url = run(
        "gh",
        &["pr", "create", "--head", branch, "--fill"],
        Some(&root),
    )
    .await?;
    eprintln!("{GREEN}pull request:{RESET} {}", url.trim());
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn proxy_checks_token_path_and_budget_and_injects_key() {
        // A fake upstream that echoes which key it received.
        let up = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = up.accept().await {
                tokio::spawn(async move {
                    let (_, _, h, _) = read_request(&mut s).await.unwrap();
                    let key = h
                        .iter()
                        .find(|(k, _)| k == "x-api-key")
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default();
                    let body = format!("{{\"key\":\"{key}\"}}");
                    let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await;
                });
            }
        });
        let mut settings = Settings::default();
        settings.providers.insert(
            "up".into(),
            ProviderConfig {
                kind: ProviderKind::Anthropic,
                base_url: Some(format!("http://{up_addr}")),
                api_key_env: Some("VENUS_TEST_UPSTREAM_KEY".into()),
                max_tokens_field: None,
                extra_headers: Default::default(),
                send_reasoning: false,
            },
        );
        std::env::set_var("VENUS_TEST_UPSTREAM_KEY", "real-secret");
        let p = start_proxy(&settings, "up", [127, 0, 0, 1].into(), 2)
            .await
            .unwrap();
        let c = reqwest::Client::new();
        let url = format!("http://{}/v1/messages", p.addr);
        let r = c
            .post(&url)
            .header("x-api-key", "wrong")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);
        let r = c
            .post(format!("http://{}/v1/files", p.addr))
            .header("x-api-key", &p.token)
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403);
        let r = c
            .post(&url)
            .header("x-api-key", &p.token)
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.text().await.unwrap(), "{\"key\":\"real-secret\"}");
        let _ = c
            .post(&url)
            .header("x-api-key", &p.token)
            .body("{}")
            .send()
            .await
            .unwrap();
        let r = c
            .post(&url)
            .header("x-api-key", &p.token)
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 429);
    }
}
