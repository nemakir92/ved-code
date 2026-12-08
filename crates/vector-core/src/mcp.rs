//! Minimal Model Context Protocol client (JSON-RPC 2.0) over stdio and Streamable HTTP.
//! Supports initialize, tools/list (paginated) and tools/call. Tools are exposed to the model as
//! `mcp__<server>__<tool>` and always go through the permission engine (default: ask).

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, Mutex};

use crate::config::McpServerConfig;

const PROTOCOL_VERSION: &str = "2025-06-18";

#[derive(Debug, Clone)]
pub struct McpToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

enum Transport {
    Stdio {
        stdin: Mutex<tokio::process::ChildStdin>,
        pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
        _child: tokio::process::Child,
    },
    Http {
        url: String,
        headers: Vec<(String, String)>,
        client: reqwest::Client,
        session: Mutex<Option<String>>,
    },
}

pub struct McpClient {
    pub server: String,
    transport: Transport,
    next_id: AtomicU64,
}

impl McpClient {
    pub async fn connect(
        server: &str,
        cfg: &McpServerConfig,
        base_env: &[(String, String)],
    ) -> Result<Arc<Self>> {
        let transport = match cfg {
            McpServerConfig::Stdio { command, args, env } => {
                let mut child = tokio::process::Command::new(command)
                    .args(args)
                    .env_clear()
                    .envs(base_env.iter().cloned())
                    .envs(env.iter().map(|(k, v)| (k.clone(), expand_env(v))))
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .with_context(|| format!("starting MCP server '{server}' ({command})"))?;
                let stdout = child.stdout.take().unwrap();
                let stdin = child.stdin.take().unwrap();
                let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>> = Arc::default();
                let p2 = pending.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stdout).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let Ok(v) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        if let Some(id) = v.get("id").and_then(|i| i.as_u64()) {
                            if v.get("method").is_none() {
                                if let Some(tx) = p2.lock().await.remove(&id) {
                                    let _ = tx.send(v);
                                }
                            }
                        }
                    }
                });
                Transport::Stdio {
                    stdin: Mutex::new(stdin),
                    pending,
                    _child: child,
                }
            }
            McpServerConfig::Http { url, headers } => Transport::Http {
                url: url.clone(),
                headers: headers
                    .iter()
                    .map(|(k, v)| (k.clone(), expand_env(v)))
                    .collect(),
                client: reqwest::Client::builder()
                    .timeout(Duration::from_secs(120))
                    .build()?,
                session: Mutex::new(None),
            },
        };
        let c = Arc::new(Self {
            server: server.into(),
            transport,
            next_id: AtomicU64::new(1),
        });
        c.request(
            "initialize",
            json!({"protocolVersion": PROTOCOL_VERSION, "capabilities": {}, "clientInfo": {"name": "vector-code", "version": env!("CARGO_PKG_VERSION")}}),
        )
        .await?;
        c.notify("notifications/initialized", json!({})).await?;
        Ok(c)
    }

    async fn send_raw(&self, msg: &Value, expect: Option<u64>) -> Result<Option<Value>> {
        match &self.transport {
            Transport::Stdio { stdin, pending, .. } => {
                let rx = if let Some(id) = expect {
                    let (tx, rx) = oneshot::channel();
                    pending.lock().await.insert(id, tx);
                    Some(rx)
                } else {
                    None
                };
                {
                    let mut w = stdin.lock().await;
                    w.write_all(format!("{msg}\n").as_bytes()).await?;
                    w.flush().await?;
                }
                match rx {
                    Some(rx) => Ok(Some(
                        tokio::time::timeout(Duration::from_secs(120), rx)
                            .await
                            .map_err(|_| anyhow!("MCP server '{}' timed out", self.server))??,
                    )),
                    None => Ok(None),
                }
            }
            Transport::Http {
                url,
                headers,
                client,
                session,
            } => {
                let mut rb = client
                    .post(url)
                    .header("Accept", "application/json, text/event-stream")
                    .json(msg);
                for (k, v) in headers {
                    rb = rb.header(k, v);
                }
                if let Some(s) = session.lock().await.as_ref() {
                    rb = rb.header("Mcp-Session-Id", s);
                }
                let resp = rb.send().await?;
                if let Some(s) = resp
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|v| v.to_str().ok())
                {
                    *session.lock().await = Some(s.to_string());
                }
                if !resp.status().is_success() {
                    bail!(
                        "MCP HTTP {}: {}",
                        resp.status(),
                        resp.text().await.unwrap_or_default()
                    );
                }
                if expect.is_none() {
                    return Ok(None);
                }
                let ct = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let body = resp.text().await?;
                if ct.contains("text/event-stream") {
                    for line in body.lines() {
                        if let Some(d) = line.strip_prefix("data:") {
                            if let Ok(v) = serde_json::from_str::<Value>(d.trim()) {
                                if v.get("id").and_then(|i| i.as_u64()) == expect {
                                    return Ok(Some(v));
                                }
                            }
                        }
                    }
                    bail!("no response in MCP event stream");
                }
                Ok(Some(serde_json::from_str(&body)?))
            }
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let v = self
            .send_raw(
                &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
                Some(id),
            )
            .await?
            .unwrap();
        if let Some(e) = v.get("error") {
            bail!("MCP error from '{}': {}", self.server, e);
        }
        Ok(v["result"].clone())
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.send_raw(
            &json!({"jsonrpc":"2.0","method":method,"params":params}),
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn list_tools(&self) -> Result<Vec<McpToolInfo>> {
        let mut out = vec![];
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let r = self.request("tools/list", params).await?;
            for t in r["tools"].as_array().cloned().unwrap_or_default() {
                out.push(McpToolInfo {
                    name: t["name"].as_str().unwrap_or("").into(),
                    description: t["description"].as_str().unwrap_or("").into(),
                    input_schema: if t["inputSchema"].is_object() {
                        t["inputSchema"].clone()
                    } else {
                        json!({"type":"object"})
                    },
                });
            }
            cursor = r["nextCursor"].as_str().map(String::from);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// Returns (text, images(base64, mime), is_error)
    pub async fn call_tool(
        &self,
        name: &str,
        args: Value,
    ) -> Result<(String, Vec<(String, String)>, bool)> {
        let r = self
            .request("tools/call", json!({"name": name, "arguments": args}))
            .await?;
        let mut text = vec![];
        let mut images = vec![];
        for c in r["content"].as_array().cloned().unwrap_or_default() {
            match c["type"].as_str() {
                Some("text") => text.push(c["text"].as_str().unwrap_or("").to_string()),
                Some("image") => images.push((
                    c["data"].as_str().unwrap_or("").into(),
                    c["mimeType"].as_str().unwrap_or("image/png").into(),
                )),
                Some("resource") => {
                    text.push(c["resource"]["text"].as_str().unwrap_or("").to_string())
                }
                _ => text.push(c.to_string()),
            }
        }
        if text.is_empty() && r.get("structuredContent").is_some() {
            text.push(r["structuredContent"].to_string());
        }
        Ok((
            text.join("\n"),
            images,
            r["isError"].as_bool().unwrap_or(false),
        ))
    }
}

/// `${VAR}` expansion for MCP env/header values so secrets stay in the environment, not in settings.
fn expand_env(v: &str) -> String {
    let re = regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap();
    re.replace_all(v, |c: &regex::Captures| {
        std::env::var(&c[1]).unwrap_or_default()
    })
    .into_owned()
}
