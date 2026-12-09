//! Audit trail and OpenTelemetry export.
//!
//! The audit log is JSON Lines, one file per month, mode 0600. Every line carries the SHA-256 of
//! the previous line (`prev`), so deleting or editing a line breaks the chain and
//! `venus audit verify` reports where. Records: session start, every permission decision, every
//! tool result, approvals and model usage.
//!
//! With `telemetry.otlp_endpoint` set, the same records are exported as OTLP/HTTP JSON log
//! records, plus counters (tokens, cost, tool calls) as metrics every 30 seconds.
//!
//! The usage log (on by default, `usage_log` in settings) keeps a privacy-safe copy of each
//! record for `venus monitor`: only the fields in [`USAGE_FIELDS`] — names, counts, timings,
//! decisions — never subjects, commands, paths, inputs or output.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

use crate::config::Settings;
use crate::managed::{AuditSettings, TelemetrySettings};
use crate::security::secrets::redact;

fn user_name() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "unknown".into())
}

fn host_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .unwrap_or_else(|| "unknown".into())
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Make tool input safe to record: secrets redacted, long strings cut.
pub fn sanitize(v: &Value) -> Value {
    match v {
        Value::String(s) => {
            let (r, _) = redact(s);
            Value::String(if r.len() > 2000 {
                let mut e = 2000;
                while !r.is_char_boundary(e) {
                    e -= 1;
                }
                format!("{}…[{} bytes]", &r[..e], r.len())
            } else {
                r
            })
        }
        Value::Array(a) => Value::Array(a.iter().take(50).map(sanitize).collect()),
        Value::Object(o) => {
            Value::Object(o.iter().map(|(k, v)| (k.clone(), sanitize(v))).collect())
        }
        x => x.clone(),
    }
}

struct FileSink {
    dir: PathBuf,
    prev: String,
    current: Option<PathBuf>,
}

impl FileSink {
    fn path_for_now(&self) -> PathBuf {
        self.dir.join(format!(
            "audit-{}.jsonl",
            chrono::Utc::now().format("%Y-%m")
        ))
    }

    fn last_hash(p: &Path) -> String {
        std::fs::read_to_string(p)
            .ok()
            .and_then(|s| {
                s.lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .map(|l| format!("{:x}", Sha256::digest(l.as_bytes())))
            })
            .unwrap_or_else(|| "genesis".into())
    }

    fn write(&mut self, mut rec: Map<String, Value>) -> std::io::Result<()> {
        let p = self.path_for_now();
        if self.current.as_ref() != Some(&p) {
            std::fs::create_dir_all(&self.dir)?;
            self.prev = Self::last_hash(&p);
            self.current = Some(p.clone());
        }
        rec.insert("prev".into(), json!(self.prev));
        let line = Value::Object(rec).to_string();
        let mut o = std::fs::OpenOptions::new();
        o.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut f = o.open(&p)?;
        writeln!(f, "{line}")?;
        self.prev = format!("{:x}", Sha256::digest(line.as_bytes()));
        Ok(())
    }
}

/// Fields copied into the usage log. Everything else (subject, input, reason, cwd, …) is dropped.
pub const USAGE_FIELDS: &[&str] = &[
    "ts",
    "event",
    "session",
    "user",
    "host",
    "venus",
    "surface",
    "project",
    "agent",
    "model",
    "tool",
    "decision",
    "mode",
    "is_error",
    "ok",
    "ms",
    "wait_ms",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "reasoning_tokens",
    "cost_usd",
    "output_bytes",
    "error_kind",
    "resumed",
];

struct UsageSink {
    dir: PathBuf,
}

impl UsageSink {
    fn write(&self, rec: &Map<String, Value>) -> std::io::Result<()> {
        let keep: Map<String, Value> = rec
            .iter()
            .filter(|(k, _)| USAGE_FIELDS.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        std::fs::create_dir_all(&self.dir)?;
        let p = self.dir.join(format!(
            "usage-{}.jsonl",
            chrono::Utc::now().format("%Y-%m")
        ));
        let mut o = std::fs::OpenOptions::new();
        o.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        writeln!(o.open(&p)?, "{}", Value::Object(keep))
    }

    /// Delete monthly files older than `months` (by the month in their name).
    fn prune(&self, months: u32) {
        if months == 0 {
            return;
        }
        use chrono::Datelike;
        let now = chrono::Utc::now();
        let cutoff = now.year() * 12 + now.month0() as i32 - months as i32;
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Some(ym) = name
                .strip_prefix("usage-")
                .and_then(|s| s.strip_suffix(".jsonl"))
            else {
                continue;
            };
            let mut it = ym.split('-');
            if let (Some(Ok(y)), Some(Ok(m))) = (
                it.next().map(str::parse::<i32>),
                it.next().map(str::parse::<i32>),
            ) {
                if y * 12 + (m - 1) < cutoff {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
}

/// Where the usage log lives for these settings.
pub fn usage_dir(s: &Settings) -> PathBuf {
    s.usage_log
        .dir
        .as_deref()
        .map(|d| crate::config::expand_tilde(&d.replace("{user}", &user_name())))
        .unwrap_or_else(|| crate::config::venus_home().join("usage"))
}

#[derive(Default)]
struct Counters {
    sums: BTreeMap<(String, Vec<(String, String)>), f64>,
}

/// Shared by every agent in a session.
pub struct Audit {
    base: Map<String, Value>,
    file: Option<Mutex<FileSink>>,
    usage: Option<UsageSink>,
    include_inputs: bool,
    otel: Option<mpsc::UnboundedSender<Msg>>,
    otel_inputs: bool,
    counters: Arc<Mutex<Counters>>,
}

impl Audit {
    /// None when neither the audit log nor telemetry is configured.
    pub fn from_settings(s: &Settings, session_id: &str, cwd: &Path) -> Option<Arc<Audit>> {
        let a: &AuditSettings = &s.audit;
        let t: &TelemetrySettings = &s.telemetry;
        if !a.enabled && t.otlp_endpoint.is_none() && !s.usage_log.enabled {
            return None;
        }
        let mut base = Map::new();
        base.insert("session".into(), json!(session_id));
        base.insert("user".into(), json!(user_name()));
        base.insert("host".into(), json!(host_name()));
        base.insert("cwd".into(), json!(cwd));
        base.insert("venus".into(), json!(env!("CARGO_PKG_VERSION")));
        base.insert(
            "surface".into(),
            json!(std::env::var("VENUS_SURFACE").unwrap_or_else(|_| "terminal".into())),
        );
        base.insert(
            "project".into(),
            json!(cwd
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()),
        );
        if let Some(m) = &s.managed {
            if let Some(src) = &m.source {
                base.insert("policy".into(), json!(src));
            }
        }
        let file = a.enabled.then(|| {
            let dir = a
                .dir
                .as_deref()
                .map(|d| crate::config::expand_tilde(&d.replace("{user}", &user_name())))
                .unwrap_or_else(|| crate::config::venus_home().join("audit"));
            Mutex::new(FileSink {
                dir,
                prev: String::new(),
                current: None,
            })
        });
        let usage = s.usage_log.enabled.then(|| {
            let u = UsageSink { dir: usage_dir(s) };
            u.prune(s.usage_log.retention_months);
            u
        });
        let counters: Arc<Mutex<Counters>> = Arc::default();
        let otel = t
            .otlp_endpoint
            .clone()
            .and_then(|ep| start_exporter(ep, t, &base, counters.clone()));
        Some(Arc::new(Audit {
            base,
            file,
            usage,
            include_inputs: a.include_inputs,
            otel,
            otel_inputs: t.include_inputs,
            counters,
        }))
    }

    pub fn record(&self, kind: &str, fields: Value) {
        let mut rec = Map::new();
        rec.insert("ts".into(), json!(now_rfc3339()));
        rec.insert("event".into(), json!(kind));
        for (k, v) in &self.base {
            rec.insert(k.clone(), v.clone());
        }
        if let Value::Object(f) = &fields {
            for (k, v) in f {
                if k == "input" && !self.include_inputs {
                    continue;
                }
                rec.insert(k.clone(), v.clone());
            }
        }
        if let Some(f) = &self.file {
            if let Err(e) = f.lock().unwrap().write(rec.clone()) {
                eprintln!("venus: could not write the audit log: {e}");
            }
        }
        if let Some(u) = &self.usage {
            // Best effort: a full disk must not stop the session.
            let _ = u.write(&rec);
        }
        if let Some(tx) = &self.otel {
            let mut r = rec.clone();
            if !self.otel_inputs {
                r.remove("input");
            }
            let _ = tx.send(Msg::Record(Value::Object(r)));
        }
    }

    pub fn count(&self, name: &str, attrs: &[(&str, &str)], v: f64) {
        if self.otel.is_none() {
            return;
        }
        let key = (
            name.to_string(),
            attrs
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
        );
        *self.counters.lock().unwrap().sums.entry(key).or_insert(0.0) += v;
    }

    pub fn tool_input(&self, input: &Value) -> Value {
        sanitize(input)
    }

    /// Send everything queued for telemetry (call before the process exits).
    pub async fn flush(&self) {
        if let Some(tx) = &self.otel {
            let (done, wait) = tokio::sync::oneshot::channel();
            if tx.send(Msg::Flush(done)).is_ok() {
                let _ = tokio::time::timeout(Duration::from_secs(5), wait).await;
            }
        }
    }
}

// ───────────────────────────── OTLP/HTTP JSON exporter ─────────────────────────────

fn kv(k: &str, v: &Value) -> Value {
    let val = match v {
        Value::String(s) => json!({"stringValue": s}),
        Value::Bool(b) => json!({"boolValue": b}),
        Value::Number(n) if n.is_i64() => json!({"intValue": n.to_string()}),
        Value::Number(n) => json!({"doubleValue": n.as_f64()}),
        Value::Null => json!({"stringValue": ""}),
        other => json!({"stringValue": other.to_string()}),
    };
    json!({"key": k, "value": val})
}

fn expand_env(s: &str) -> String {
    let re = regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap();
    re.replace_all(s, |c: &regex::Captures| {
        std::env::var(&c[1]).unwrap_or_default()
    })
    .to_string()
}

enum Msg {
    Record(Value),
    Flush(tokio::sync::oneshot::Sender<()>),
}

struct Exporter {
    client: reqwest::Client,
    endpoint: String,
    headers: Vec<(String, String)>,
    resource: Value,
    start: u128,
}

impl Exporter {
    async fn post(&self, path: &str, body: Value) {
        let mut rb = self
            .client
            .post(format!("{}{path}", self.endpoint))
            .json(&body);
        for (k, v) in &self.headers {
            rb = rb.header(k, v);
        }
        if let Err(e) = rb.send().await.and_then(|r| r.error_for_status()) {
            eprintln!(
                "venus: telemetry export failed: {}",
                crate::net::error_chain(&e)
            );
        }
    }

    async fn logs(&self, batch: &mut Vec<Value>) {
        if batch.is_empty() {
            return;
        }
        let records: Vec<Value> = batch
            .drain(..)
            .map(|r| {
                let body = r["event"].as_str().unwrap_or("event").to_string();
                let warn = r["decision"] == "deny" || r["is_error"] == true;
                let attrs: Vec<Value> = r
                    .as_object()
                    .map(|o| o.iter().filter(|(k, _)| *k != "prev").map(|(k, v)| kv(&format!("venus.{k}"), v)).collect())
                    .unwrap_or_default();
                json!({"timeUnixNano": now_nanos().to_string(), "severityText": if warn { "WARN" } else { "INFO" },
                       "severityNumber": if warn { 13 } else { 9 }, "body": {"stringValue": body}, "attributes": attrs})
            })
            .collect();
        let body = json!({"resourceLogs": [{"resource": self.resource, "scopeLogs": [{"scope": {"name": "venus-code"}, "logRecords": records}]}]});
        self.post("/v1/logs", body).await;
    }

    async fn metrics(&self, counters: &Arc<Mutex<Counters>>) {
        let metrics: Vec<Value> = {
            let c = counters.lock().unwrap();
            let mut by: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            for ((name, attrs), v) in &c.sums {
                by.entry(name.clone()).or_default().push(json!({
                    "startTimeUnixNano": self.start.to_string(), "timeUnixNano": now_nanos().to_string(), "asDouble": v,
                    "attributes": attrs.iter().map(|(k, v)| kv(k, &json!(v))).collect::<Vec<_>>()
                }));
            }
            by.into_iter()
                .map(|(name, dps)| json!({"name": name, "sum": {"aggregationTemporality": 2, "isMonotonic": true, "dataPoints": dps}}))
                .collect()
        };
        if !metrics.is_empty() {
            let body = json!({"resourceMetrics": [{"resource": self.resource, "scopeMetrics": [{"scope": {"name": "venus-code"}, "metrics": metrics}]}]});
            self.post("/v1/metrics", body).await;
        }
    }
}

fn start_exporter(
    endpoint: String,
    t: &TelemetrySettings,
    base: &Map<String, Value>,
    counters: Arc<Mutex<Counters>>,
) -> Option<mpsc::UnboundedSender<Msg>> {
    tokio::runtime::Handle::try_current().ok()?;
    let client = crate::net::client_builder()
        .and_then(|b| Ok(b.timeout(Duration::from_secs(10)).build()?))
        .ok()?;
    let mut res: Vec<Value> = vec![
        kv("service.name", &json!("venus-code")),
        kv("service.version", &json!(env!("CARGO_PKG_VERSION"))),
    ];
    for k in ["user", "host"] {
        if let Some(v) = base.get(k) {
            res.push(kv(&format!("{k}.name"), v));
        }
    }
    for (k, v) in &t.resource {
        res.push(kv(k, &json!(v)));
    }
    let ex = Exporter {
        client,
        endpoint: endpoint.trim_end_matches('/').to_string(),
        headers: t
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), expand_env(v)))
            .collect(),
        resource: json!({"attributes": res}),
        start: now_nanos(),
    };
    let (tx, mut rx) = mpsc::unbounded_channel::<Msg>();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        tick.tick().await;
        let mut batch: Vec<Value> = vec![];
        loop {
            tokio::select! {
                m = rx.recv() => match m {
                    Some(Msg::Record(r)) => {
                        batch.push(r);
                        if batch.len() >= 50 {
                            ex.logs(&mut batch).await;
                        }
                    }
                    Some(Msg::Flush(done)) => {
                        ex.logs(&mut batch).await;
                        ex.metrics(&counters).await;
                        let _ = done.send(());
                    }
                    None => {
                        ex.logs(&mut batch).await;
                        ex.metrics(&counters).await;
                        break;
                    }
                },
                _ = tick.tick() => {
                    ex.logs(&mut batch).await;
                    ex.metrics(&counters).await;
                }
            }
        }
    });
    Some(tx)
}

/// Check the hash chain of an audit file. Ok(lines) or Err(line number, reason).
pub fn verify(path: &Path) -> std::result::Result<usize, (usize, String)> {
    let text = std::fs::read_to_string(path).map_err(|e| (0, e.to_string()))?;
    let mut prev = "genesis".to_string();
    let mut n = 0;
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(line).map_err(|e| (i + 1, format!("not JSON: {e}")))?;
        let got = v["prev"].as_str().unwrap_or("");
        if got != prev {
            return Err((
                i + 1,
                "chain broken: a line before this one was changed or removed".into(),
            ));
        }
        prev = format!("{:x}", Sha256::digest(line.as_bytes()));
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_detects_tampering_and_inputs_are_redacted() {
        let d = tempfile::tempdir().unwrap();
        let s = Settings {
            audit: AuditSettings {
                enabled: true,
                dir: Some(d.path().display().to_string()),
                include_inputs: true,
            },
            ..Settings::default()
        };
        let a = Audit::from_settings(&s, "sess", d.path()).unwrap();
        a.record("tool_decision", json!({"tool": "Bash", "decision": "allow", "input": sanitize(&json!({"command": "echo sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}))}));
        a.record("tool_result", json!({"tool": "Bash", "is_error": false}));
        a.record("tool_result", json!({"tool": "Bash", "is_error": true}));
        let f = std::fs::read_dir(d.path())
            .unwrap()
            .flatten()
            .next()
            .unwrap()
            .path();
        assert_eq!(verify(&f), Ok(3));
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(!text.contains("AAAAAAAAAAAAAAAAAAAA"), "{text}");
        let lines: Vec<&str> = text.lines().collect();
        std::fs::write(&f, format!("{}\n{}\n", lines[0], lines[2])).unwrap();
        assert_eq!(verify(&f).unwrap_err().0, 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::metadata(&f).unwrap().permissions().mode();
        }
    }
}
