//! `vmax ops`: a small read-only web page showing usage, cost, speed, errors and safety
//! decisions, built from the local usage log (or, for a team, a folder of users' logs).
//!
//! Security: binds to 127.0.0.1 by default; every data request needs the random token from
//! the printed URL (sent in the `Authorization` header, never in a query string); on loopback
//! the `Host` header must name the loopback address (DNS-rebinding guard); responses carry a
//! strict Content-Security-Policy; only GET is served and nothing can be changed.

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Local, TimeZone, Utc};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const INDEX_HTML: &str = include_str!("ops_page/index.html");
const APP_JS: &str = include_str!("ops_page/app.js");
const APP_CSS: &str = include_str!("ops_page/app.css");

/// Sessions with no `session_end` and activity this recent count as running now.
const ACTIVE_WINDOW_MIN: i64 = 15;

// ───────────────────────────── reading the logs ─────────────────────────────

/// The log files to read: in each directory (searched up to three levels deep), the usage log
/// files if there are any, else the audit files — never both, so nothing is counted twice.
pub fn log_files(dirs: &[PathBuf]) -> Vec<PathBuf> {
    fn walk(d: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        let mut usage = vec![];
        let mut audit = vec![];
        let mut sub = vec![];
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            // Links are not followed: a log folder can be written by others (V-max Server).
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                sub.push(p);
            } else if name.starts_with("usage-") && name.ends_with(".jsonl") {
                usage.push(p);
            } else if name.starts_with("audit-") && name.ends_with(".jsonl") {
                audit.push(p);
            }
        }
        out.extend(if usage.is_empty() { audit } else { usage });
        if depth < 3 {
            for s in sub {
                walk(&s, depth + 1, out);
            }
        }
    }
    let mut out = vec![];
    for d in dirs {
        if d.is_file() {
            out.push(d.clone());
        } else {
            walk(d, 0, &mut out);
        }
    }
    out.sort();
    out.dedup();
    out
}

/// "2026-12" from "usage-2026-12.jsonl" / "audit-2026-12.jsonl".
fn file_month(p: &Path) -> Option<(i32, u32)> {
    let n = p.file_stem()?.to_string_lossy().to_string();
    let ym = n.split_once('-')?.1;
    let (y, m) = ym.split_once('-')?;
    Some((y.parse().ok()?, m.parse().ok()?))
}

/// Records from `files` with a timestamp in [from, to]. Files whose month is wholly outside
/// the range are skipped without reading.
pub fn read_records(files: &[PathBuf], from: DateTime<Utc>, to: DateTime<Utc>) -> Vec<Value> {
    use chrono::Datelike;
    let lo = from.year() * 12 + from.month0() as i32;
    let hi = to.year() * 12 + to.month0() as i32;
    let mut out = vec![];
    for f in files {
        if let Some((y, m)) = file_month(f) {
            let k = y * 12 + m as i32 - 1;
            if k < lo || k > hi {
                continue;
            }
        }
        let Ok(file) = std::fs::File::open(f) else {
            continue;
        };
        for line in std::io::BufReader::new(file).lines().map_while(|l| l.ok()) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(ts) = v["ts"]
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            else {
                continue;
            };
            let ts = ts.with_timezone(&Utc);
            if ts >= from && ts <= to {
                out.push(v);
            }
        }
    }
    out
}

// ───────────────────────────── the summary ─────────────────────────────

#[derive(Debug, Clone, Default)]
pub struct Query {
    pub days: f64,
    pub user: Option<String>,
    pub project: Option<String>,
    pub surface: Option<String>,
    pub model: Option<String>,
}

impl Query {
    pub fn from_params(q: &str) -> Query {
        let mut out = Query {
            days: 7.0,
            ..Default::default()
        };
        for pair in q.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let v = url_decode(v);
            let v = (!v.is_empty()).then_some(v);
            match k {
                "days" => {
                    out.days = v
                        .and_then(|d| d.parse().ok())
                        .filter(|d: &f64| *d > 0.0)
                        .unwrap_or(7.0)
                        .min(400.0)
                }
                "user" => out.user = v,
                "project" => out.project = v,
                "surface" => out.surface = v,
                "model" => out.model = v,
                _ => {}
            }
        }
        out
    }
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => match (hex(b[i + 1]), hex(b[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h * 16 + l);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn pct(v: &mut [f64], p: f64) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let rank = ((p / 100.0) * v.len() as f64).ceil() as usize;
    Some(v[rank.clamp(1, v.len()) - 1])
}

fn s(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or("").to_string()
}

fn n(v: &Value, k: &str) -> f64 {
    v[k].as_f64().unwrap_or(0.0)
}

#[derive(Default)]
struct Sess {
    user: String,
    host: String,
    project: String,
    surface: String,
    model: String,
    start: Option<DateTime<Utc>>,
    last: Option<DateTime<Utc>>,
    ended: bool,
    ok: Option<bool>,
    cost: f64,
    model_calls: u64,
    tool_calls: u64,
    tool_errors: u64,
    model_errors: u64,
    denials: u64,
    tokens: u64,
    unpriced: u64,
}

#[derive(Default)]
struct Bucket {
    cost: f64,
    input: f64,
    output: f64,
    cache_read: f64,
    model_calls: u64,
    tool_calls: u64,
    tool_errors: u64,
    model_errors: u64,
    sessions: u64,
}

#[derive(Default)]
struct ModelAgg {
    calls: u64,
    errors: u64,
    input: f64,
    output: f64,
    cache_read: f64,
    reasoning: f64,
    cost: f64,
    unpriced: u64,
    ms: Vec<f64>,
}

#[derive(Default)]
struct ToolAgg {
    calls: u64,
    errors: u64,
    denied: u64,
    ms: Vec<f64>,
}

#[derive(Default)]
struct WhoAgg {
    sessions: u64,
    cost: f64,
    model_calls: u64,
    tool_calls: u64,
    denials: u64,
    last: Option<DateTime<Utc>>,
}

/// Build the page's data from `records` (any order) for the window ending at `now`.
pub fn summarize(records: &[Value], q: &Query, now: DateTime<Utc>) -> Value {
    let from = now - Duration::seconds((q.days * 86400.0) as i64);
    let hourly = q.days <= 2.0;
    let keep = |v: &Value| {
        q.user.as_deref().is_none_or(|u| v["user"] == u)
            && q.project.as_deref().is_none_or(|p| v["project"] == p)
            && q.surface.as_deref().is_none_or(|x| v["surface"] == x)
    };
    // Filter lists come from everything in range, before filtering.
    let mut users_all: BTreeMap<String, ()> = BTreeMap::new();
    let mut projects_all: BTreeMap<String, ()> = BTreeMap::new();
    let mut surfaces_all: BTreeMap<String, ()> = BTreeMap::new();
    let mut models_all: BTreeMap<String, ()> = BTreeMap::new();

    let mut sessions: HashMap<String, Sess> = HashMap::new();
    let mut buckets: BTreeMap<i64, Bucket> = BTreeMap::new();
    let mut models: BTreeMap<String, ModelAgg> = BTreeMap::new();
    let mut tools: BTreeMap<String, ToolAgg> = BTreeMap::new();
    let mut decisions: BTreeMap<String, u64> = BTreeMap::new();
    let mut waits: Vec<f64> = vec![];
    let mut errors: Vec<Value> = vec![];
    let mut error_kinds: BTreeMap<String, u64> = BTreeMap::new();

    let bucket_key = |t: DateTime<Utc>| -> i64 {
        let l = t.with_timezone(&Local);
        let start = if hourly {
            l.date_naive().and_hms_opt(chrono::Timelike::hour(&l), 0, 0)
        } else {
            l.date_naive().and_hms_opt(0, 0, 0)
        }
        .unwrap();
        Local
            .from_local_datetime(&start)
            .earliest()
            .map(|d| d.timestamp())
            .unwrap_or_else(|| t.timestamp())
    };

    let mut recs: Vec<(DateTime<Utc>, &Value)> = records
        .iter()
        .filter_map(|v| {
            let ts = DateTime::parse_from_rfc3339(v["ts"].as_str()?)
                .ok()?
                .with_timezone(&Utc);
            (ts >= from && ts <= now).then_some((ts, v))
        })
        .collect();
    recs.sort_by_key(|(t, _)| *t);

    for (ts, v) in &recs {
        for (m, k) in [
            (&mut users_all, "user"),
            (&mut projects_all, "project"),
            (&mut surfaces_all, "surface"),
        ] {
            let x = s(v, k);
            if !x.is_empty() {
                m.insert(x, ());
            }
        }
        if !keep(v) {
            continue;
        }
        let model_name = s(v, "model");
        if v["event"] == "model_call" && !model_name.is_empty() {
            models_all.insert(model_name.clone(), ());
        }
        if let Some(m) = &q.model {
            // A model filter keeps model records for that model, and everything else.
            if (v["event"] == "model_call" || v["event"] == "model_error") && &model_name != m {
                continue;
            }
        }
        let sid = s(v, "session");
        let sess = sessions.entry(sid.clone()).or_default();
        for (field, k) in [
            (&mut sess.user, "user"),
            (&mut sess.host, "host"),
            (&mut sess.project, "project"),
            (&mut sess.surface, "surface"),
        ] {
            if field.is_empty() {
                *field = s(v, k);
            }
        }
        sess.start = Some(sess.start.map_or(*ts, |x| x.min(*ts)));
        sess.last = Some(sess.last.map_or(*ts, |x| x.max(*ts)));
        let b = buckets.entry(bucket_key(*ts)).or_default();
        match v["event"].as_str().unwrap_or("") {
            "session_start" => {
                b.sessions += 1;
                if sess.model.is_empty() {
                    sess.model = model_name.clone();
                }
            }
            "session_end" => {
                sess.ended = true;
                sess.ok = v["ok"].as_bool();
            }
            "model_call" => {
                let cost = v["cost_usd"].as_f64();
                let m = models.entry(model_name.clone()).or_default();
                m.calls += 1;
                m.input += n(v, "input_tokens");
                m.output += n(v, "output_tokens");
                m.cache_read += n(v, "cache_read_tokens");
                m.reasoning += n(v, "reasoning_tokens");
                m.cost += cost.unwrap_or(0.0);
                if cost.is_none() {
                    m.unpriced += 1;
                    sess.unpriced += 1;
                }
                if let Some(ms) = v["ms"].as_f64() {
                    m.ms.push(ms);
                }
                b.cost += cost.unwrap_or(0.0);
                b.input += n(v, "input_tokens");
                b.output += n(v, "output_tokens");
                b.cache_read += n(v, "cache_read_tokens");
                b.model_calls += 1;
                sess.cost += cost.unwrap_or(0.0);
                sess.model_calls += 1;
                sess.tokens += (n(v, "input_tokens") + n(v, "output_tokens")) as u64;
                if v["agent"] == "main" || sess.model.is_empty() {
                    sess.model = model_name.clone();
                }
            }
            "model_error" => {
                let kind = s(v, "error_kind");
                models.entry(model_name.clone()).or_default().errors += 1;
                b.model_errors += 1;
                sess.model_errors += 1;
                *error_kinds.entry(kind.clone()).or_default() += 1;
                errors.push(json!({"ts": v["ts"], "session": sid, "user": v["user"], "project": v["project"],
                    "kind": "model", "name": model_name, "detail": kind}));
            }
            "tool_result" => {
                let t = tools.entry(s(v, "tool")).or_default();
                t.calls += 1;
                if let Some(ms) = v["ms"].as_f64() {
                    t.ms.push(ms);
                }
                b.tool_calls += 1;
                sess.tool_calls += 1;
                if v["is_error"] == true {
                    t.errors += 1;
                    b.tool_errors += 1;
                    sess.tool_errors += 1;
                    errors.push(json!({"ts": v["ts"], "session": sid, "user": v["user"], "project": v["project"],
                        "kind": "tool", "name": v["tool"], "detail": "returned an error"}));
                }
            }
            "tool_decision" => {
                let d = s(v, "decision");
                *decisions.entry(d.clone()).or_default() += 1;
                if let Some(w) = v["wait_ms"].as_f64() {
                    waits.push(w);
                }
                if d == "deny" || d == "denied_by_user" {
                    tools.entry(s(v, "tool")).or_default().denied += 1;
                    sess.denials += 1;
                }
            }
            _ => {}
        }
    }
    sessions.retain(|k, _| !k.is_empty());

    // Totals.
    let sum = |f: &dyn Fn(&ModelAgg) -> f64| models.values().map(f).sum::<f64>();
    let input = sum(&|m| m.input);
    let cache_read = sum(&|m| m.cache_read);
    let output = sum(&|m| m.output);
    let reasoning = sum(&|m| m.reasoning);
    let total_cost = sum(&|m| m.cost);
    let model_calls: u64 = models.values().map(|m| m.calls).sum();
    let model_errors: u64 = models.values().map(|m| m.errors).sum();
    let tool_calls: u64 = tools.values().map(|t| t.calls).sum();
    let tool_errors: u64 = tools.values().map(|t| t.errors).sum();
    let mut all_ms: Vec<f64> = models.values().flat_map(|m| m.ms.clone()).collect();
    let active: Vec<&Sess> = sessions
        .values()
        .filter(|x| {
            !x.ended
                && x.last
                    .is_some_and(|l| now - l < Duration::minutes(ACTIVE_WINDOW_MIN))
        })
        .collect();
    let denials = decisions.get("deny").copied().unwrap_or(0)
        + decisions.get("denied_by_user").copied().unwrap_or(0);
    let unpriced: u64 = models.values().map(|m| m.unpriced).sum();

    // Per user / project.
    let mut users: BTreeMap<String, WhoAgg> = BTreeMap::new();
    let mut projects: BTreeMap<String, WhoAgg> = BTreeMap::new();
    let mut surfaces: BTreeMap<String, u64> = BTreeMap::new();
    for x in sessions.values() {
        for (m, k) in [(&mut users, &x.user), (&mut projects, &x.project)] {
            let w = m
                .entry(if k.is_empty() {
                    "unknown".into()
                } else {
                    k.clone()
                })
                .or_default();
            w.sessions += 1;
            w.cost += x.cost;
            w.model_calls += x.model_calls;
            w.tool_calls += x.tool_calls;
            w.denials += x.denials;
            w.last = w.last.max(x.last);
        }
        *surfaces
            .entry(if x.surface.is_empty() {
                "unknown".into()
            } else {
                x.surface.clone()
            })
            .or_default() += 1;
    }
    let who = |m: BTreeMap<String, WhoAgg>, key: &str| -> Vec<Value> {
        let mut v: Vec<Value> = m
            .into_iter()
            .map(|(k, w)| {
                json!({key: k, "sessions": w.sessions, "cost_usd": w.cost, "model_calls": w.model_calls,
                       "tool_calls": w.tool_calls, "denials": w.denials, "last_seen": w.last.map(|t| t.to_rfc3339())})
            })
            .collect();
        v.sort_by(|a, b| {
            n(b, "cost_usd")
                .partial_cmp(&n(a, "cost_usd"))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    n(b, "sessions")
                        .partial_cmp(&n(a, "sessions"))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });
        v
    };

    // Buckets: fill gaps so the chart has an even time axis (local days or hours).
    let mut series = vec![];
    let mut starts: Vec<i64> = vec![];
    if hourly {
        let mut t = bucket_key(from);
        while t <= bucket_key(now) {
            starts.push(t);
            t += 3600;
        }
    } else {
        let mut d = from.with_timezone(&Local).date_naive();
        let last = now.with_timezone(&Local).date_naive();
        while d <= last {
            if let Some(x) = Local
                .from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap())
                .earliest()
            {
                starts.push(x.timestamp());
            }
            d = d.succ_opt().unwrap_or(last + chrono::Days::new(1));
        }
    }
    for t in starts {
        let b = buckets.remove(&t).unwrap_or_default();
        series.push(json!({"start": Local.timestamp_opt(t, 0).single().map(|d| d.to_rfc3339()),
            "cost_usd": b.cost, "input_tokens": b.input, "output_tokens": b.output, "cache_read_tokens": b.cache_read,
            "model_calls": b.model_calls, "tool_calls": b.tool_calls, "tool_errors": b.tool_errors,
            "model_errors": b.model_errors, "sessions": b.sessions}));
    }

    let mut model_rows: Vec<Value> = models
        .into_iter()
        .map(|(k, mut m)| {
            json!({"model": k, "calls": m.calls, "errors": m.errors, "input_tokens": m.input, "output_tokens": m.output,
                   "cache_read_tokens": m.cache_read, "reasoning_tokens": m.reasoning, "cost_usd": m.cost,
                   "unpriced_calls": m.unpriced, "p50_ms": pct(&mut m.ms, 50.0), "p95_ms": pct(&mut m.ms, 95.0)})
        })
        .collect();
    model_rows.sort_by(|a, b| {
        n(b, "cost_usd")
            .partial_cmp(&n(a, "cost_usd"))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                n(b, "calls")
                    .partial_cmp(&n(a, "calls"))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    let mut tool_rows: Vec<Value> = tools
        .into_iter()
        .filter(|(k, _)| !k.is_empty())
        .map(|(k, mut t)| {
            json!({"tool": k, "calls": t.calls, "errors": t.errors, "denied": t.denied,
                   "p50_ms": pct(&mut t.ms, 50.0), "p95_ms": pct(&mut t.ms, 95.0)})
        })
        .collect();
    tool_rows.sort_by(|a, b| {
        n(b, "calls")
            .partial_cmp(&n(a, "calls"))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut sess_rows: Vec<(DateTime<Utc>, Value)> = sessions
        .iter()
        .map(|(id, x)| {
            let running = !x.ended && x.last.is_some_and(|l| now - l < Duration::minutes(ACTIVE_WINDOW_MIN));
            (
                x.start.unwrap_or(now),
                json!({"session": id, "user": x.user, "host": x.host, "project": x.project, "surface": x.surface,
                    "model": x.model, "start": x.start.map(|t| t.to_rfc3339()), "last": x.last.map(|t| t.to_rfc3339()),
                    "duration_s": match (x.start, x.last) { (Some(a), Some(b)) => (b - a).num_seconds(), _ => 0 },
                    "status": if running { "running" } else if x.ended { if x.ok == Some(false) { "failed" } else { "ended" } } else { "stopped" },
                    "cost_usd": x.cost, "model_calls": x.model_calls, "tool_calls": x.tool_calls,
                    "errors": x.tool_errors + x.model_errors, "denials": x.denials, "tokens": x.tokens,
                    "unpriced_calls": x.unpriced}),
            )
        })
        .collect();
    sess_rows.sort_by_key(|x| std::cmp::Reverse(x.0));
    errors.reverse();
    errors.truncate(25);

    let keys = |m: BTreeMap<String, ()>| m.into_keys().collect::<Vec<_>>();
    json!({
        "generated_at": now.to_rfc3339(),
        "range": {"from": from.to_rfc3339(), "to": now.to_rfc3339(), "days": q.days, "bucket": if hourly { "hour" } else { "day" }},
        "filters": {"users": keys(users_all), "projects": keys(projects_all), "surfaces": keys(surfaces_all), "models": keys(models_all)},
        "totals": {
            "sessions": sessions.len(), "active_sessions": active.len(),
            "users": users.len(), "projects": projects.len(),
            "cost_usd": total_cost, "unpriced_calls": unpriced,
            "input_tokens": input, "output_tokens": output,
            "cache_read_tokens": cache_read, "reasoning_tokens": reasoning,
            "cache_hit_rate": if input > 0.0 { Some(cache_read / input) } else { None },
            "model_calls": model_calls, "model_errors": model_errors,
            "model_p50_ms": pct(&mut all_ms, 50.0), "model_p95_ms": pct(&mut all_ms, 95.0),
            "tool_calls": tool_calls, "tool_errors": tool_errors,
            "tool_error_rate": if tool_calls > 0 { Some(tool_errors as f64 / tool_calls as f64) } else { None },
            "denials": denials,
            "approval_wait_p50_ms": pct(&mut waits.clone(), 50.0), "approval_wait_p95_ms": pct(&mut waits, 95.0),
        },
        "series": series,
        "models": model_rows,
        "tools": tool_rows,
        "decisions": decisions,
        "error_kinds": error_kinds,
        "surfaces": surfaces,
        "users": who(users, "user"),
        "projects": who(projects, "project"),
        "sessions": sess_rows.into_iter().take(60).map(|(_, v)| v).collect::<Vec<_>>(),
        "errors": errors,
    })
}

// ───────────────────────────── the server ─────────────────────────────

pub struct Options {
    pub host: IpAddr,
    pub port: u16,
    pub dirs: Vec<PathBuf>,
    pub open: bool,
    pub token: Option<String>,
    pub title: String,
}

struct State {
    token: String,
    dirs: Vec<PathBuf>,
    loopback: bool,
    port: u16,
    title: String,
}

fn random_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub async fn serve(o: Options) -> Result<()> {
    let listener = match tokio::net::TcpListener::bind(SocketAddr::new(o.host, o.port)).await {
        Ok(l) => l,
        Err(e) if o.port != 0 && e.kind() == std::io::ErrorKind::AddrInUse => {
            eprintln!("port {} is in use; picking a free one", o.port);
            tokio::net::TcpListener::bind(SocketAddr::new(o.host, 0)).await?
        }
        Err(e) => {
            return Err(e).with_context(|| format!("could not listen on {}:{}", o.host, o.port))
        }
    };
    let addr = listener.local_addr()?;
    let token = o.token.unwrap_or_else(random_token);
    let shown_host = if o.host.is_unspecified() {
        "127.0.0.1".to_string()
    } else if o.host.is_ipv6() {
        format!("[{}]", o.host)
    } else {
        o.host.to_string()
    };
    let url = format!("http://{shown_host}:{}/#token={token}", addr.port());
    println!("V-max Ops: {url}");
    println!(
        "Reading {}. Press Ctrl+C to stop.",
        o.dirs
            .iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    if !o.host.is_loopback() {
        eprintln!(
            "warning: listening on {} — anyone who can reach this address and has the token can read the page",
            o.host
        );
    }
    if o.open {
        open_browser(&url);
    }
    let state = Arc::new(State {
        token,
        dirs: o.dirs,
        loopback: o.host.is_loopback(),
        port: addr.port(),
        title: o.title,
    });
    loop {
        let (sock, _) = listener.accept().await?;
        let st = state.clone();
        tokio::spawn(async move {
            let _ = handle(sock, st).await;
        });
    }
}

pub(crate) fn open_browser(url: &str) {
    let wsl = std::fs::read_to_string("/proc/version")
        .map(|v| v.to_ascii_lowercase().contains("microsoft"))
        .unwrap_or(false);
    let tries: Vec<(&str, Vec<&str>)> = if cfg!(target_os = "macos") {
        vec![("open", vec![url])]
    } else if wsl {
        vec![("wslview", vec![url]), ("explorer.exe", vec![url])]
    } else {
        vec![("xdg-open", vec![url])]
    };
    for (cmd, args) in tries {
        if std::process::Command::new(cmd)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
        {
            return;
        }
    }
}

struct Request {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
}

async fn read_request(sock: &mut tokio::net::TcpStream) -> Option<Request> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    loop {
        let n = tokio::time::timeout(std::time::Duration::from_secs(10), sock.read(&mut chunk))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > 16 * 1024 {
            return None;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_string();
    let target = first.next()?.to_string();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let mut headers = HashMap::new();
    for l in lines {
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some(Request {
        method,
        path: path.to_string(),
        query: query.to_string(),
        headers,
    })
}

async fn respond(
    sock: &mut tokio::net::TcpStream,
    status: &str,
    ctype: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\n\
Cross-Origin-Resource-Policy: same-origin\r\n\
Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n\
Connection: close\r\n\r\n",
        body.len()
    );
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(body).await?;
    sock.shutdown().await
}

fn host_ok(st: &State, host: Option<&String>) -> bool {
    if !st.loopback {
        return true;
    }
    let Some(h) = host else { return false };
    let p = st.port;
    [
        format!("127.0.0.1:{p}"),
        format!("localhost:{p}"),
        format!("[::1]:{p}"),
    ]
    .iter()
    .any(|x| x.eq_ignore_ascii_case(h))
}

async fn handle(mut sock: tokio::net::TcpStream, st: Arc<State>) -> std::io::Result<()> {
    let Some(req) = read_request(&mut sock).await else {
        return Ok(());
    };
    let json_t = "application/json; charset=utf-8";
    if req.method != "GET" && req.method != "HEAD" {
        return respond(
            &mut sock,
            "405 Method Not Allowed",
            "text/plain",
            b"read-only",
        )
        .await;
    }
    if !host_ok(&st, req.headers.get("host")) {
        return respond(
            &mut sock,
            "421 Misdirected Request",
            "text/plain",
            b"unexpected Host header",
        )
        .await;
    }
    match req.path.as_str() {
        "/" | "/index.html" => {
            let page = INDEX_HTML.replace("{{TITLE}}", &html_escape(&st.title));
            respond(
                &mut sock,
                "200 OK",
                "text/html; charset=utf-8",
                page.as_bytes(),
            )
            .await
        }
        "/app.js" => {
            respond(
                &mut sock,
                "200 OK",
                "text/javascript; charset=utf-8",
                APP_JS.as_bytes(),
            )
            .await
        }
        "/app.css" => {
            respond(
                &mut sock,
                "200 OK",
                "text/css; charset=utf-8",
                APP_CSS.as_bytes(),
            )
            .await
        }
        "/api/health" => {
            let b = json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}).to_string();
            respond(&mut sock, "200 OK", json_t, b.as_bytes()).await
        }
        "/api/summary" => {
            let auth = req
                .headers
                .get("authorization")
                .and_then(|a| a.strip_prefix("Bearer "))
                .unwrap_or("");
            if !ct_eq(auth, &st.token) {
                return respond(
                    &mut sock,
                    "401 Unauthorized",
                    json_t,
                    br#"{"error":"missing or wrong token"}"#,
                )
                .await;
            }
            let q = Query::from_params(&req.query);
            let dirs = st.dirs.clone();
            let body = tokio::task::spawn_blocking(move || summary_for(&dirs, &q))
                .await
                .unwrap_or_else(|e| json!({"error": e.to_string()}));
            respond(&mut sock, "200 OK", json_t, body.to_string().as_bytes()).await
        }
        _ => respond(&mut sock, "404 Not Found", "text/plain", b"not found").await,
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Read the logs in `dirs` and summarise them (also used by `vmax ops --summary`).
pub fn summary_for(dirs: &[PathBuf], q: &Query) -> Value {
    let now = Utc::now();
    let from = now - Duration::seconds((q.days * 86400.0) as i64);
    let files = log_files(dirs);
    let recs = read_records(&files, from, now);
    let mut v = summarize(&recs, q, now);
    if let Value::Object(o) = &mut v {
        let mut src = Map::new();
        src.insert(
            "dirs".into(),
            json!(dirs
                .iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()),
        );
        src.insert("files".into(), json!(files.len()));
        src.insert("records".into(), json!(recs.len()));
        o.insert("source".into(), Value::Object(src));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(min_ago: i64, now: DateTime<Utc>) -> String {
        (now - Duration::minutes(min_ago)).to_rfc3339()
    }

    #[test]
    fn summarises_usage() {
        let now = Utc::now();
        let r = |m: i64, e: &str, extra: Value| {
            let mut v = json!({"ts": at(m, now), "event": e, "session": "s1", "user": "ana", "project": "app",
                               "surface": "terminal"});
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            v
        };
        let mut recs = vec![
            r(
                30,
                "session_start",
                json!({"model": "anthropic/claude-sonnet-5-5"}),
            ),
            r(
                29,
                "model_call",
                json!({"model": "anthropic/claude-sonnet-5-5", "agent": "main", "input_tokens": 1000,
                "output_tokens": 200, "cache_read_tokens": 800, "ms": 1200, "cost_usd": 0.01}),
            ),
            r(
                28,
                "tool_decision",
                json!({"tool": "Bash", "decision": "approved_once", "wait_ms": 4000}),
            ),
            r(
                28,
                "tool_result",
                json!({"tool": "Bash", "ms": 300, "is_error": false}),
            ),
            r(
                27,
                "tool_decision",
                json!({"tool": "Bash", "decision": "deny"}),
            ),
            r(
                26,
                "tool_result",
                json!({"tool": "Edit", "ms": 5, "is_error": true}),
            ),
            r(
                25,
                "model_error",
                json!({"model": "anthropic/claude-sonnet-5-5", "error_kind": "rate_limit", "ms": 50}),
            ),
            r(
                24,
                "model_call",
                json!({"model": "openai/gpt-5", "agent": "main", "input_tokens": 500,
                "output_tokens": 50, "ms": 800}),
            ),
            r(20, "session_end", json!({"ok": true})),
        ];
        // A second user's running session, and a record outside the window.
        recs.push(json!({"ts": at(2, now), "event": "session_start", "session": "s2", "user": "ben", "project": "api", "surface": "headless"}));
        recs.push(json!({"ts": (now - Duration::days(30)).to_rfc3339(), "event": "model_call", "session": "old",
                         "model": "x", "cost_usd": 99.0}));
        let v = summarize(
            &recs,
            &Query {
                days: 7.0,
                ..Default::default()
            },
            now,
        );
        let t = &v["totals"];
        assert_eq!(t["sessions"], 2);
        assert_eq!(t["active_sessions"], 1);
        assert_eq!(t["users"], 2);
        assert!((t["cost_usd"].as_f64().unwrap() - 0.01).abs() < 1e-9);
        assert_eq!(t["unpriced_calls"], 1);
        assert_eq!(t["model_calls"], 2);
        assert_eq!(t["model_errors"], 1);
        assert_eq!(t["tool_calls"], 2);
        assert_eq!(t["tool_errors"], 1);
        assert_eq!(t["denials"], 1);
        assert_eq!(t["approval_wait_p50_ms"], 4000.0);
        assert!((t["cache_hit_rate"].as_f64().unwrap() - 800.0 / 1500.0).abs() < 1e-9);
        assert_eq!(v["models"][0]["model"], "anthropic/claude-sonnet-5-5");
        assert_eq!(v["models"][0]["errors"], 1);
        assert_eq!(v["error_kinds"]["rate_limit"], 1);
        let bash = v["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["tool"] == "Bash")
            .unwrap();
        assert_eq!(bash["denied"], 1);
        assert_eq!(v["sessions"][0]["session"], "s2");
        assert_eq!(v["sessions"][0]["status"], "running");
        assert_eq!(v["sessions"][1]["status"], "ended");
        assert_eq!(v["series"].as_array().unwrap().len(), 8); // 7 days + today
        assert_eq!(v["errors"].as_array().unwrap().len(), 2);

        // Filters.
        let only_ben = summarize(
            &recs,
            &Query {
                days: 7.0,
                user: Some("ben".into()),
                ..Default::default()
            },
            now,
        );
        assert_eq!(only_ben["totals"]["sessions"], 1);
        assert_eq!(only_ben["totals"]["cost_usd"], 0.0);
        assert_eq!(only_ben["filters"]["users"], json!(["ana", "ben"]));
        let hourly = summarize(
            &recs,
            &Query {
                days: 1.0,
                ..Default::default()
            },
            now,
        );
        assert_eq!(hourly["range"]["bucket"], "hour");
        assert!(hourly["series"].as_array().unwrap().len() >= 24);
    }

    #[test]
    fn query_parsing_and_files() {
        let q = Query::from_params("days=30&user=ana%20b&project=&model=openai%2Fgpt-5");
        assert_eq!(q.days, 30.0);
        assert_eq!(q.user.as_deref(), Some("ana b"));
        assert_eq!(q.project, None);
        assert_eq!(q.model.as_deref(), Some("openai/gpt-5"));
        assert_eq!(Query::from_params("days=-3").days, 7.0);
        assert_eq!(Query::from_params("days=9999").days, 400.0);

        let d = tempfile::tempdir().unwrap();
        // One user with both logs (usage wins), one with only audit.
        std::fs::create_dir_all(d.path().join("ana")).unwrap();
        std::fs::create_dir_all(d.path().join("ben")).unwrap();
        std::fs::write(d.path().join("ana/usage-2026-12.jsonl"), "").unwrap();
        std::fs::write(d.path().join("ana/audit-2026-12.jsonl"), "").unwrap();
        std::fs::write(d.path().join("ben/audit-2026-11.jsonl"), "").unwrap();
        std::fs::write(d.path().join("ben/notes.txt"), "").unwrap();
        let f = log_files(&[d.path().to_path_buf()]);
        let names: Vec<String> = f
            .iter()
            .map(|p| p.strip_prefix(d.path()).unwrap().display().to_string())
            .collect();
        assert_eq!(
            names,
            vec!["ana/usage-2026-12.jsonl", "ben/audit-2026-11.jsonl"]
        );
        assert_eq!(file_month(&f[0]), Some((2026, 12)));
        assert!(ct_eq("abc", "abc") && !ct_eq("abc", "abd") && !ct_eq("abc", "ab"));
    }
}
