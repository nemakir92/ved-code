//! `/usage`: what this session, today, the last 7 days and this month cost, from the local usage
//! log (`~/.vmax/usage`), plus the team server's budget when models come through one.

use chrono::{DateTime, Duration, Local, NaiveDate, TimeZone, Utc};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

use crate::term::{BOLD, CYAN, DIM, RESET, YELLOW};
use crate::tracker::{fmt_tokens, Tracker};
use vmax_core::config::Settings;
use vmax_core::pricing::format_usd;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Period {
    pub calls: u64,
    pub cost: f64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub sessions: usize,
    /// Some calls had no known price, so `cost` is a lower bound.
    pub unpriced: bool,
}

#[derive(Debug, Default)]
pub struct LocalUsage {
    pub today: Period,
    pub week: Period,
    pub month: Period,
    /// The last 7 days, oldest first: (day, cost, tokens).
    pub days: Vec<(NaiveDate, f64, u64)>,
    /// This month by model and by project, most expensive first.
    pub models: Vec<(String, f64, u64)>,
    pub projects: Vec<(String, f64, u64)>,
}

#[derive(Default)]
struct Acc {
    p: Period,
    sessions: HashSet<String>,
}

impl Acc {
    fn add(&mut self, v: &Value, cost: Option<f64>, tin: u64, tout: u64) {
        self.p.calls += 1;
        match cost {
            Some(c) => self.p.cost += c,
            None => self.p.unpriced = true,
        }
        self.p.tokens_in += tin;
        self.p.tokens_out += tout;
        if let Some(s) = v["session"].as_str() {
            self.sessions.insert(s.to_string());
        }
    }
    fn done(mut self) -> Period {
        self.p.sessions = self.sessions.len();
        self.p
    }
}

fn local_midnight(d: NaiveDate) -> DateTime<Utc> {
    Local
        .from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap())
        .earliest()
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0).unwrap()))
}

/// The start of the window `/usage` reads: whichever is earlier of this month's first day and
/// 6 days ago (local time).
pub fn window_start(now: DateTime<Local>) -> DateTime<Utc> {
    use chrono::Datelike;
    let today = now.date_naive();
    let month = today.with_day(1).unwrap_or(today);
    local_midnight(month.min(today - Duration::days(6)))
}

/// Model calls in `records` (usage-log lines) summed into today, the last 7 days and this month.
pub fn summarize(records: &[Value], now: DateTime<Local>) -> LocalUsage {
    use chrono::Datelike;
    let today = now.date_naive();
    let week_from = today - Duration::days(6);
    let month_from = today.with_day(1).unwrap_or(today);
    let (mut t, mut w, mut m) = (Acc::default(), Acc::default(), Acc::default());
    let mut days: BTreeMap<NaiveDate, (f64, u64)> = (0..7)
        .map(|i| (week_from + Duration::days(i), (0.0, 0)))
        .collect();
    let mut models: BTreeMap<String, (f64, u64)> = BTreeMap::new();
    let mut projects: BTreeMap<String, (f64, u64)> = BTreeMap::new();
    let n = |v: &Value, k: &str| v[k].as_u64().unwrap_or(0);
    for v in records {
        if v["event"] != "model_call" {
            continue;
        }
        let Some(ts) = v["ts"]
            .as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        else {
            continue;
        };
        let day = ts.with_timezone(&Local).date_naive();
        if day > today {
            continue;
        }
        let cost = v["cost_usd"].as_f64();
        let tin = n(v, "input_tokens") + n(v, "cache_read_tokens") + n(v, "cache_write_tokens");
        let tout = n(v, "output_tokens");
        if day == today {
            t.add(v, cost, tin, tout);
        }
        if day >= week_from {
            w.add(v, cost, tin, tout);
            if let Some(d) = days.get_mut(&day) {
                d.0 += cost.unwrap_or(0.0);
                d.1 += tin + tout;
            }
        }
        if day >= month_from {
            m.add(v, cost, tin, tout);
            let bump = |map: &mut BTreeMap<String, (f64, u64)>, k: &str| {
                let e = map.entry(k.to_string()).or_default();
                e.0 += cost.unwrap_or(0.0);
                e.1 += tin + tout;
            };
            bump(&mut models, v["model"].as_str().unwrap_or("?"));
            let p = v["project"].as_str().unwrap_or("");
            bump(&mut projects, if p.is_empty() { "?" } else { p });
        }
    }
    let ranked = |map: BTreeMap<String, (f64, u64)>| {
        let mut v: Vec<(String, f64, u64)> = map.into_iter().map(|(k, (c, n))| (k, c, n)).collect();
        v.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.2.cmp(&a.2)).then(a.0.cmp(&b.0)));
        v
    };
    LocalUsage {
        today: t.done(),
        week: w.done(),
        month: m.done(),
        days: days.into_iter().map(|(d, (c, n))| (d, c, n)).collect(),
        models: ranked(models),
        projects: ranked(projects),
    }
}

fn period_line(label: &str, p: &Period) -> String {
    if p.calls == 0 {
        return format!("  {label:<12} {DIM}nothing yet{RESET}");
    }
    format!(
        "  {label:<12} {BOLD}{:>9}{RESET}{}  {} in · {} out  {DIM}{} call{} · {} session{}{RESET}",
        format_usd(p.cost),
        if p.unpriced { "+" } else { " " },
        fmt_tokens(p.tokens_in),
        fmt_tokens(p.tokens_out),
        p.calls,
        if p.calls == 1 { "" } else { "s" },
        p.sessions,
        if p.sessions == 1 { "" } else { "s" },
    )
}

fn bar(frac: f64, width: usize) -> String {
    let f = (frac.clamp(0.0, 1.0) * width as f64).round() as usize;
    format!(
        "{CYAN}{}{DIM}{}{RESET}",
        "█".repeat(f),
        "░".repeat(width - f)
    )
}

/// The text `/usage` prints.
pub fn render(
    session: (f64, bool, u64),
    local: Result<LocalUsage, String>,
    server: Option<Result<Value, String>>,
) -> String {
    let mut o = vec![format!("{BOLD}Usage{RESET}")];
    o.push(format!(
        "  {:<12} {BOLD}{:>9}{RESET}{}  {} tokens",
        "This session",
        format_usd(session.0),
        if session.1 { "+" } else { " " },
        fmt_tokens(session.2)
    ));
    match local {
        Err(note) => o.push(format!("  {DIM}{note}{RESET}")),
        Ok(l) => {
            o.push(period_line("Today", &l.today));
            o.push(period_line("Last 7 days", &l.week));
            o.push(period_line("This month", &l.month));
            if l.week.calls > 0 {
                o.push(String::new());
                let max = l.days.iter().map(|d| d.1).fold(0.0, f64::max);
                let max_t = l.days.iter().map(|d| d.2).max().unwrap_or(0);
                for (d, c, n) in &l.days {
                    // Scale by cost; by tokens when nothing here has a price (local models).
                    let frac = if max > 0.0 {
                        c / max
                    } else if max_t > 0 {
                        *n as f64 / max_t as f64
                    } else {
                        0.0
                    };
                    o.push(format!(
                        "  {DIM}{}{RESET}  {}  {:>9}  {DIM}{}{RESET}",
                        d.format("%a %d %b"),
                        bar(frac, 24),
                        format_usd(*c),
                        if *n == 0 {
                            String::new()
                        } else {
                            format!("{} tokens", fmt_tokens(*n))
                        }
                    ));
                }
            }
            let top = |title: &str, rows: &[(String, f64, u64)], o: &mut Vec<String>| {
                if rows.is_empty() {
                    return;
                }
                o.push(String::new());
                o.push(format!("  {DIM}{title}{RESET}"));
                for (k, c, n) in rows.iter().take(5) {
                    o.push(format!(
                        "    {k:<32} {:>9}  {DIM}{} tokens{RESET}",
                        format_usd(*c),
                        fmt_tokens(*n)
                    ));
                }
                if rows.len() > 5 {
                    o.push(format!("    {DIM}… and {} more{RESET}", rows.len() - 5));
                }
            };
            top("This month by model", &l.models, &mut o);
            if l.projects.len() > 1 {
                top("This month by project", &l.projects, &mut o);
            }
            if l.month.unpriced {
                o.push(format!(
                    "  {DIM}+ some models have no known price; add them under \"pricing\" in settings.json{RESET}"
                ));
            }
        }
    }
    match server {
        None => {}
        Some(Err(e)) => {
            o.push(String::new());
            o.push(format!("  {YELLOW}Team server: {e}{RESET}"));
        }
        Some(Ok(v)) => {
            o.push(String::new());
            let b = &v["budget"];
            let spent = b["spent_usd"].as_f64().unwrap_or(0.0);
            let server_today: f64 = {
                let d = Utc::now().format("%Y-%m-%d").to_string();
                v["days"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|x| x["day"] == d.as_str())
                    .filter_map(|x| x["cost_usd"].as_f64())
                    .sum()
            };
            let who = v["user"].as_str().unwrap_or("");
            if b["key_mode"] == "own" {
                o.push(format!(
                    "  {BOLD}Team server{RESET} {DIM}({who}){RESET}  you use your own keys there, so it sets no budget"
                ));
            } else {
                match b["limit_usd"].as_f64() {
                    Some(limit) if limit > 0.0 => {
                        let frac = spent / limit;
                        o.push(format!(
                            "  {BOLD}Team server{RESET} {DIM}({who}){RESET}  monthly budget  {}  {} of {} ({:.0}%){}",
                            bar(frac, 24),
                            format_usd(spent),
                            format_usd(limit),
                            frac * 100.0,
                            if frac >= 1.0 { format!("  {YELLOW}used up: ask your administrator{RESET}") } else { format!("  {DIM}{} left{RESET}", format_usd((limit - spent).max(0.0))) }
                        ));
                    }
                    _ => o.push(format!(
                        "  {BOLD}Team server{RESET} {DIM}({who}){RESET}  {} this month, no budget limit",
                        format_usd(spent)
                    )),
                }
            }
            o.push(format!(
                "  {DIM}  counted by the server across all your terminals and the web app; {} today (UTC){RESET}",
                format_usd(server_today)
            ));
        }
    }
    o.join("\n")
}

/// The team server whose gateway these settings use, and the token for it.
fn server_target(s: &Settings) -> Option<(String, String)> {
    s.providers.iter().find_map(|(name, cfg)| {
        let url = cfg.base_url.as_deref()?;
        let i = url.find("/gw/")?;
        let (token, _) = vmax_core::credentials::resolve_cfg(name, cfg)?;
        Some((url[..i].to_string(), token))
    })
}

/// This person's spend and budget on the team server, if models come through one.
pub async fn server_usage(s: &Settings) -> Option<Result<Value, String>> {
    let (base, token) = server_target(s)?;
    let go = async {
        let c = vmax_core::net::client_builder()
            .map_err(|e| e.to_string())?
            .timeout(std::time::Duration::from_secs(8))
            .build()
            .map_err(|e| e.to_string())?;
        let r = c
            .get(format!("{base}/api/usage"))
            .header("x-vmax", "1")
            .header("x-api-key", token)
            .send()
            .await
            .map_err(|_| format!("couldn't reach {base} (is it running?)"))?;
        let status = r.status();
        let v: Value = r.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            let msg = v["error"]
                .as_str()
                .or(v["error"]["message"].as_str())
                .map(String::from);
            return Err(msg.unwrap_or_else(|| format!("{base} answered {status}")));
        }
        Ok(v)
    };
    Some(go.await)
}

/// Everything `/usage` shows.
pub async fn report(s: &Settings, tracker: &Tracker) -> String {
    let (cost, unpriced) = tracker.cost();
    let u = tracker.total_usage();
    let tokens = u.input_tokens + u.cache_read_tokens + u.cache_write_tokens + u.output_tokens;
    let dir = vmax_core::audit::usage_dir(s);
    let enabled = s.usage_log.enabled;
    let local = tokio::task::spawn_blocking(move || {
        let now = Local::now();
        let files = crate::ops::log_files(std::slice::from_ref(&dir));
        let recs = crate::ops::read_records(&files, window_start(now), now.with_timezone(&Utc));
        if recs.is_empty() && !enabled {
            Err(
                "history is off (usage_log.enabled = false), so only this session is shown"
                    .to_string(),
            )
        } else {
            Ok(summarize(&recs, now))
        }
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    let server = server_usage(s).await;
    render((cost, unpriced, tokens), local, server)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(ts: DateTime<Local>, session: &str, model: &str, cost: Option<f64>) -> Value {
        json!({"ts": ts.with_timezone(&Utc).to_rfc3339(), "event": "model_call", "session": session,
               "model": model, "project": "app", "input_tokens": 100, "cache_read_tokens": 900,
               "output_tokens": 50, "cost_usd": cost})
    }

    #[test]
    fn sums_today_week_and_month() {
        let now = Local.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap();
        let recs = vec![
            call(now - Duration::hours(1), "a", "claude-x", Some(1.0)),
            call(now - Duration::hours(2), "a", "claude-x", Some(0.5)),
            call(now - Duration::days(3), "b", "gpt-y", Some(2.0)),
            call(now - Duration::days(8), "c", "gpt-y", Some(4.0)), // this month, not this week
            call(
                Local.with_ymd_and_hms(2026, 11, 30, 12, 0, 0).unwrap(),
                "d",
                "z",
                Some(9.0),
            ), // last month
            json!({"ts": now.with_timezone(&Utc).to_rfc3339(), "event": "tool_result", "session": "a"}),
            call(now - Duration::hours(3), "e", "local/llama", None),
        ];
        let u = summarize(&recs, now);
        assert_eq!(u.today.calls, 3);
        assert!((u.today.cost - 1.5).abs() < 1e-9);
        assert!(u.today.unpriced);
        assert_eq!(u.today.sessions, 2);
        assert_eq!(u.today.tokens_in, 3000);
        assert_eq!(u.today.tokens_out, 150);
        assert_eq!(u.week.calls, 4);
        assert!((u.week.cost - 3.5).abs() < 1e-9);
        assert_eq!(u.month.calls, 5);
        assert!((u.month.cost - 7.5).abs() < 1e-9);
        assert_eq!(u.models[0].0, "gpt-y");
        assert_eq!(u.days.len(), 7);
        assert_eq!(u.days[6].0, now.date_naive());
        assert!((u.days[6].1 - 1.5).abs() < 1e-9);
        // the window reaches back far enough for both the month and the week
        assert!(window_start(now) <= (now - Duration::days(6)).with_timezone(&Utc));
    }

    #[test]
    fn renders_every_part() {
        let now = Local::now();
        let u = summarize(&[call(now, "a", "claude-x", Some(0.25))], now);
        let server = json!({"user": "asha", "budget": {"limit_usd": 50.0, "spent_usd": 12.5, "key_mode": "org"}, "days": []});
        let t = render((0.25, false, 1050), Ok(u), Some(Ok(server)));
        for want in [
            "This session",
            "Today",
            "Last 7 days",
            "This month",
            "claude-x",
            "Team server",
            "$12.50 of $50.00 (25%)",
            "$37.50 left",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
        let empty = render((0.0, false, 0), Ok(summarize(&[], now)), None);
        assert!(empty.contains("nothing yet") && !empty.contains("Team server"));
        let off = render(
            (0.0, false, 0),
            Err("history is off".into()),
            Some(Err("couldn't reach x".into())),
        );
        assert!(off.contains("history is off") && off.contains("couldn't reach x"));
        let own = render(
            (0.0, false, 0),
            Err(String::new()),
            Some(Ok(
                json!({"user": "a", "budget": {"key_mode": "own", "spent_usd": 0.0}}),
            )),
        );
        assert!(own.contains("your own keys"));
    }

    #[test]
    fn finds_the_team_server_from_gateway_providers() {
        let mut s = Settings::default();
        assert!(server_target(&s).is_none());
        let cfg: vmax_core::config::ProviderConfig = serde_json::from_value(json!({
            "kind": "anthropic", "base_url": "https://vmax.example.com/gw/anthropic", "api_key_env": "VMAX_TEST_USAGE_TOKEN"
        })).unwrap();
        s.providers.insert("anthropic".into(), cfg);
        std::env::set_var("VMAX_TEST_USAGE_TOKEN", "vcli-abc");
        assert_eq!(
            server_target(&s),
            Some(("https://vmax.example.com".into(), "vcli-abc".into()))
        );
        std::env::remove_var("VMAX_TEST_USAGE_TOKEN");
    }
}
