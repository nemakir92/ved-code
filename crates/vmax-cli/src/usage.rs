//! `/usage` and `vmax usage`: what model calls cost, from the local usage log (`~/.vmax/usage`),
//! plus your budget, a month-end forecast, prompt-cache savings, the most expensive sessions,
//! and the team server's numbers when models come through one.
//!
//! - `/usage`: this session, today, the last 7 days and this month
//! - `/usage 30d | week | month | last-month | all | 2026-11 | today | yesterday`: one period
//! - `/usage budget [daily|monthly <usd> | off | warn <percent> | allow]`: your own limits
//! - `/usage team`: everyone's spend this month (team-server administrators)

use anyhow::{bail, Result};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::term::{BOLD, CYAN, DIM, GREEN, RED, RESET, YELLOW};
use crate::tracker::{fmt_tokens, Tracker};
use vmax_core::budget::{Budget, BudgetSettings};
use vmax_core::config::Settings;
use vmax_core::pricing::format_usd;

// ───────────────────────────── periods ─────────────────────────────

/// An inclusive range of local days.
#[derive(Debug, Clone, PartialEq)]
pub struct Range {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub label: String,
}

fn month_start(d: NaiveDate) -> NaiveDate {
    d.with_day(1).unwrap_or(d)
}

fn month_end(d: NaiveDate) -> NaiveDate {
    let (y, m) = if d.month() == 12 {
        (d.year() + 1, 1)
    } else {
        (d.year(), d.month() + 1)
    };
    NaiveDate::from_ymd_opt(y, m, 1).unwrap() - Duration::days(1)
}

const ALL_TIME: &str = "all time";

/// `today`, `yesterday`, `week`, `7d` / `30d` / …, `month`, `last-month`, `2026-11`, `all`.
pub fn parse_range(s: &str, today: NaiveDate) -> Result<Range> {
    let s = s.trim().to_lowercase();
    let r = |from, to, label: &str| Range {
        from,
        to,
        label: label.to_string(),
    };
    Ok(match s.as_str() {
        "today" => r(today, today, "today"),
        "yesterday" => {
            let y = today - Duration::days(1);
            r(y, y, "yesterday")
        }
        "week" => r(today - Duration::days(6), today, "the last 7 days"),
        "month" => r(month_start(today), today, "this month"),
        "last-month" | "lastmonth" => {
            let end = month_start(today) - Duration::days(1);
            r(month_start(end), end, &end.format("%B %Y").to_string())
        }
        "all" => r(
            NaiveDate::from_ymd_opt(2000, 1, 1).unwrap(),
            today,
            ALL_TIME,
        ),
        _ => {
            if let Some(n) = s.strip_suffix('d').and_then(|n| n.parse::<i64>().ok()) {
                if !(1..=3660).contains(&n) {
                    bail!("choose between 1d and 3660d");
                }
                r(
                    today - Duration::days(n - 1),
                    today,
                    &format!("the last {n} days"),
                )
            } else if let Ok(d) = NaiveDate::parse_from_str(&format!("{s}-01"), "%Y-%m-%d") {
                if d > today {
                    bail!("{s} hasn't started yet");
                }
                r(d, month_end(d).min(today), &d.format("%B %Y").to_string())
            } else {
                bail!(
                    "unknown period '{s}': use today, yesterday, week, month, last-month, all, \
                     a number of days like 30d, or a month like 2026-11"
                )
            }
        }
    })
}

fn local_midnight(d: NaiveDate) -> DateTime<Local> {
    Local
        .from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap())
        .earliest()
        .unwrap_or_else(|| Local.from_utc_datetime(&d.and_hms_opt(0, 0, 0).unwrap()))
}

// ───────────────────────────── summary ─────────────────────────────

#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct Period {
    pub calls: u64,
    pub cost_usd: f64,
    /// Prompt tokens, cached ones included.
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub sessions: usize,
    /// Some calls had no known price, so `cost_usd` is a lower bound.
    pub unpriced: bool,
    /// What prompt caching saved, net of the extra cost of writing to the cache.
    pub cache_saved_usd: f64,
}

impl Period {
    /// Share of prompt tokens read from the cache.
    pub fn cache_hit(&self) -> Option<f64> {
        (self.input_tokens > 0).then(|| self.cache_read_tokens as f64 / self.input_tokens as f64)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub name: String,
    pub cost_usd: f64,
    pub tokens: u64,
    pub calls: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionRow {
    pub id: String,
    pub started: String,
    pub project: String,
    pub model: String,
    pub cost_usd: f64,
    pub calls: u64,
    pub tokens: u64,
    /// The session's first message, when the session was saved on this computer.
    pub preview: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub label: String,
    pub total: Period,
    /// (day, cost, tokens) for every day of the range.
    pub days: Vec<(NaiveDate, f64, u64)>,
    pub models: Vec<Row>,
    pub projects: Vec<Row>,
    /// Most expensive first.
    pub sessions: Vec<SessionRow>,
}

fn num(v: &Value, k: &str) -> u64 {
    v[k].as_u64().unwrap_or(0)
}

/// Net saving of one call's cache reads and writes against paying the full input price.
fn cache_saving(v: &Value, s: &Settings) -> f64 {
    let Some(p) = v["model"]
        .as_str()
        .and_then(|m| vmax_core::pricing::lookup(s, m))
    else {
        return 0.0;
    };
    let read = p.cache_read.unwrap_or(p.input * 0.1);
    let write = p.cache_write.unwrap_or(p.input * 1.25);
    (num(v, "cache_read_tokens") as f64 * (p.input - read)
        - num(v, "cache_write_tokens") as f64 * (write - p.input))
        / 1_000_000.0
}

struct Sess {
    start: DateTime<Local>,
    project: String,
    models: HashMap<String, u64>,
    cost: f64,
    calls: u64,
    tokens: u64,
}

/// The model calls among `records` (usage-log lines) that fall in `range`, added up.
pub fn summarize(records: &[Value], range: &Range, s: &Settings) -> Summary {
    let mut total = Period::default();
    let mut session_ids: HashSet<String> = HashSet::new();
    let mut days: BTreeMap<NaiveDate, (f64, u64)> = BTreeMap::new();
    let mut models: HashMap<String, Row> = HashMap::new();
    let mut projects: HashMap<String, Row> = HashMap::new();
    let mut sessions: HashMap<String, Sess> = HashMap::new();
    let mut first: Option<NaiveDate> = None;
    for v in records {
        if v["event"] != "model_call" {
            continue;
        }
        let Some(ts) = v["ts"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        else {
            continue;
        };
        let t = ts.with_timezone(&Local);
        let day = t.date_naive();
        if day < range.from || day > range.to {
            continue;
        }
        first = Some(first.map_or(day, |f| f.min(day)));
        total.calls += 1;
        match v["cost_usd"].as_f64() {
            Some(c) => total.cost_usd += c,
            None => total.unpriced = true,
        }
        total.input_tokens += num(v, "input_tokens");
        total.output_tokens += num(v, "output_tokens");
        total.cache_read_tokens += num(v, "cache_read_tokens");
        total.cache_write_tokens += num(v, "cache_write_tokens");
        total.cache_saved_usd += cache_saving(v, s);

        let cost = v["cost_usd"].as_f64().unwrap_or(0.0);
        let tokens = num(v, "input_tokens") + num(v, "output_tokens");
        let d = days.entry(day).or_default();
        d.0 += cost;
        d.1 += tokens;
        let model = v["model"].as_str().unwrap_or("?").to_string();
        let project = match v["project"].as_str() {
            Some(p) if !p.is_empty() => p.to_string(),
            _ => "?".to_string(),
        };
        for (map, key) in [(&mut models, &model), (&mut projects, &project)] {
            let r = map.entry(key.clone()).or_insert_with(|| Row {
                name: key.clone(),
                cost_usd: 0.0,
                tokens: 0,
                calls: 0,
            });
            r.cost_usd += cost;
            r.tokens += tokens;
            r.calls += 1;
        }
        if let Some(id) = v["session"].as_str() {
            session_ids.insert(id.to_string());
            let e = sessions.entry(id.to_string()).or_insert_with(|| Sess {
                start: t,
                project: project.clone(),
                models: HashMap::new(),
                cost: 0.0,
                calls: 0,
                tokens: 0,
            });
            e.start = e.start.min(t);
            *e.models.entry(model).or_default() += 1;
            e.cost += cost;
            e.calls += 1;
            e.tokens += tokens;
        }
    }
    total.sessions = session_ids.len();
    // "all" starts at the first record, not in the year 2000.
    let from = if range.label == ALL_TIME {
        first.unwrap_or(range.to)
    } else {
        range.from
    };
    let mut all_days = vec![];
    let mut d = from;
    while d <= range.to {
        let (c, n) = days.get(&d).copied().unwrap_or_default();
        all_days.push((d, c, n));
        d += Duration::days(1);
    }
    let ranked = |m: HashMap<String, Row>| {
        let mut v: Vec<Row> = m.into_values().collect();
        v.sort_by(|a, b| {
            b.cost_usd
                .total_cmp(&a.cost_usd)
                .then(b.tokens.cmp(&a.tokens))
                .then(a.name.cmp(&b.name))
        });
        v
    };
    let mut sess: Vec<SessionRow> = sessions
        .into_iter()
        .map(|(id, s)| SessionRow {
            model: s
                .models
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
                .map(|x| x.0)
                .unwrap_or_default(),
            id,
            started: s.start.format("%Y-%m-%d %H:%M").to_string(),
            project: s.project,
            cost_usd: s.cost,
            calls: s.calls,
            tokens: s.tokens,
            preview: None,
        })
        .collect();
    sess.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then(b.tokens.cmp(&a.tokens))
            .then(a.id.cmp(&b.id))
    });
    Summary {
        from,
        to: range.to,
        label: range.label.clone(),
        total,
        days: all_days,
        models: ranked(models),
        projects: ranked(projects),
        sessions: sess,
    }
}

/// Fill in the first message of the top `n` sessions, where they were saved on this computer.
fn add_previews(s: &mut Summary, n: usize) {
    for r in s.sessions.iter_mut().take(n) {
        r.preview = vmax_core::session::SessionStore::preview_any(&r.id);
    }
}

/// Read the usage log for `range` (blocking).
pub fn load(s: &Settings, range: &Range) -> Vec<Value> {
    let dir = vmax_core::audit::usage_dir(s);
    let files = crate::ops::log_files(std::slice::from_ref(&dir));
    let from = local_midnight(range.from).with_timezone(&Utc);
    let to = local_midnight(range.to + Duration::days(1)).with_timezone(&Utc);
    crate::ops::read_records(&files, from, to)
}

// ───────────────────────────── forecast ─────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Forecast {
    pub per_day_usd: f64,
    pub month_end_usd: f64,
    /// When the monthly budget would run out at this pace, if that happens this month.
    pub budget_runs_out: Option<NaiveDate>,
}

/// This month's pace from the days so far (today counts as a whole day).
pub fn forecast(
    month_cost: f64,
    today: NaiveDate,
    monthly_budget: Option<f64>,
) -> Option<Forecast> {
    if month_cost <= 0.0 {
        return None;
    }
    let per_day = month_cost / today.day() as f64;
    let budget_runs_out = monthly_budget.filter(|b| *b > month_cost).and_then(|b| {
        let more = ((b - month_cost) / per_day).ceil() as i64;
        let d = today + Duration::days(more);
        (d <= month_end(today)).then_some(d)
    });
    Some(Forecast {
        per_day_usd: per_day,
        month_end_usd: per_day * month_end(today).day() as f64,
        budget_runs_out,
    })
}

// ───────────────────────────── rendering ─────────────────────────────

fn plural(n: u64, w: &str) -> String {
    format!("{n} {w}{}", if n == 1 { "" } else { "s" })
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n - 1).collect::<String>())
    }
}

fn period_line(label: &str, p: &Period) -> String {
    if p.calls == 0 {
        return format!("  {label:<13}{DIM}nothing yet{RESET}");
    }
    format!(
        "  {label:<13}{BOLD}{:>9}{RESET}{}  {} in · {} out  {DIM}{} · {}{RESET}",
        format_usd(p.cost_usd),
        if p.unpriced { "+" } else { " " },
        fmt_tokens(p.input_tokens),
        fmt_tokens(p.output_tokens),
        plural(p.calls, "call"),
        plural(p.sessions as u64, "session"),
    )
}

fn bar(frac: f64, width: usize, color: &str) -> String {
    let f = (frac.clamp(0.0, 1.0) * width as f64).round() as usize;
    format!(
        "{color}{}{DIM}{}{RESET}",
        "█".repeat(f),
        "░".repeat(width - f)
    )
}

fn pct_color(frac: f64) -> &'static str {
    if frac >= 1.0 {
        RED
    } else if frac >= 0.8 {
        YELLOW
    } else {
        GREEN
    }
}

/// One bar per day (up to 62 days), otherwise one per month.
fn bars(days: &[(NaiveDate, f64, u64)], o: &mut Vec<String>) {
    if days.iter().all(|d| d.2 == 0) {
        return;
    }
    let mut rows: Vec<(String, f64, u64)> = if days.len() <= 62 {
        days.iter()
            .map(|(d, c, n)| (d.format("%a %d %b").to_string(), *c, *n))
            .collect()
    } else {
        let mut m: BTreeMap<NaiveDate, (f64, u64)> = BTreeMap::new();
        for (d, c, n) in days {
            let e = m.entry(month_start(*d)).or_default();
            e.0 += c;
            e.1 += n;
        }
        m.into_iter()
            .map(|(d, (c, n))| (d.format("%b %Y   ").to_string(), c, n))
            .collect()
    };
    // Long ranges: leave out the empty days before the first call.
    while rows.len() > 7 && rows.first().is_some_and(|r| r.2 == 0) {
        rows.remove(0);
    }
    let max = rows.iter().map(|r| r.1).fold(0.0, f64::max);
    let max_t = rows.iter().map(|r| r.2).max().unwrap_or(0);
    o.push(String::new());
    for (label, c, n) in rows {
        // Scale by cost; by tokens when nothing has a price (local models).
        let frac = if max > 0.0 {
            c / max
        } else if max_t > 0 {
            n as f64 / max_t as f64
        } else {
            0.0
        };
        o.push(format!(
            "  {DIM}{label}{RESET}  {}  {:>9}  {DIM}{}{RESET}",
            bar(frac, 24, CYAN),
            format_usd(c),
            if n == 0 {
                String::new()
            } else {
                format!("{} tokens", fmt_tokens(n))
            }
        ));
    }
}

fn cache_line(p: &Period) -> Option<String> {
    let hit = p.cache_hit()?;
    if p.cache_read_tokens == 0 && p.cache_write_tokens == 0 {
        return None;
    }
    Some(format!(
        "  {:<13}{:.0}% of prompt tokens came from the cache{}",
        "Cache",
        hit * 100.0,
        if p.cache_saved_usd >= 0.005 {
            format!(
                ", saving about {BOLD}{}{RESET}",
                format_usd(p.cache_saved_usd)
            )
        } else {
            String::new()
        }
    ))
}

fn top_rows(title: &str, rows: &[Row], o: &mut Vec<String>) {
    if rows.is_empty() {
        return;
    }
    o.push(String::new());
    o.push(format!("  {DIM}{title}{RESET}"));
    for r in rows.iter().take(5) {
        o.push(format!(
            "    {:<34} {:>9}  {DIM}{} tokens · {}{RESET}",
            truncate(&r.name, 34),
            format_usd(r.cost_usd),
            fmt_tokens(r.tokens),
            plural(r.calls, "call")
        ));
    }
    if rows.len() > 5 {
        o.push(format!("    {DIM}… and {} more{RESET}", rows.len() - 5));
    }
}

fn top_sessions(title: &str, rows: &[SessionRow], o: &mut Vec<String>) {
    if rows.is_empty() {
        return;
    }
    o.push(String::new());
    o.push(format!("  {DIM}{title}{RESET}"));
    for r in rows.iter().take(5) {
        let what = match &r.preview {
            Some(p) => format!("\"{}\"", truncate(p, 44)),
            None => format!("{DIM}session {}{RESET}", truncate(&r.id, 8)),
        };
        o.push(format!(
            "    {:>9}  {DIM}{}  {:<14}{RESET} {what}",
            format_usd(r.cost_usd),
            r.started,
            truncate(&r.project, 14),
        ));
    }
}

fn budget_line(cfg: &BudgetSettings, today: f64, month: f64) -> String {
    if !cfg.is_set() {
        return format!(
            "  {:<13}{DIM}none set · /usage budget daily <usd> or /usage budget monthly <usd>{RESET}",
            "Budget"
        );
    }
    let mut parts = vec![];
    for (label, limit, spent) in [
        ("today", cfg.daily_usd, today),
        ("this month", cfg.monthly_usd, month),
    ] {
        if let Some(l) = limit.filter(|l| *l > 0.0) {
            let f = spent / l;
            parts.push(format!(
                "{label} {} {} of {} {}({:.0}%){RESET}",
                bar(f, 10, pct_color(f)),
                format_usd(spent),
                format_usd(l),
                pct_color(f),
                f * 100.0
            ));
        }
    }
    format!("  {:<13}{}", "Budget", parts.join("   "))
}

fn forecast_line(f: &Forecast, cfg: &BudgetSettings) -> String {
    let mut s = format!(
        "  {:<13}about {BOLD}{}{RESET} by month end {DIM}(at {}/day){RESET}",
        "Forecast",
        format_usd(f.month_end_usd),
        format_usd(f.per_day_usd)
    );
    if let Some(d) = f.budget_runs_out {
        s += &format!(
            "  {YELLOW}reaches your {} monthly budget around {}{RESET}",
            format_usd(cfg.monthly_usd.unwrap_or(0.0)),
            d.format("%b %d")
        );
    } else if cfg
        .monthly_usd
        .is_some_and(|b| b > 0.0 && f.month_end_usd > b)
    {
        s += &format!("  {RED}over your monthly budget{RESET}");
    }
    s
}

/// What `/usage` with no arguments shows.
pub struct Overview {
    /// This session: (cost, unpriced, prompt tokens, output tokens).
    pub session: Option<(f64, bool, u64, u64)>,
    pub today: Summary,
    pub week: Summary,
    pub month: Summary,
    pub budget: BudgetSettings,
    pub history_off: bool,
    pub server: Option<Result<Value, String>>,
}

pub fn render_overview(ov: &Overview) -> String {
    let mut o = vec![format!("{BOLD}Usage{RESET}")];
    if let Some((cost, unpriced, tin, tout)) = ov.session {
        o.push(format!(
            "  {:<13}{BOLD}{:>9}{RESET}{}  {} in · {} out",
            "This session",
            format_usd(cost),
            if unpriced { "+" } else { " " },
            fmt_tokens(tin),
            fmt_tokens(tout)
        ));
    }
    if ov.history_off {
        o.push(format!(
            "  {DIM}history is off (usage_log.enabled = false), so only this session is shown{RESET}"
        ));
    } else {
        o.push(period_line("Today", &ov.today.total));
        o.push(period_line("Last 7 days", &ov.week.total));
        o.push(period_line("This month", &ov.month.total));
        if let Some(f) = forecast(ov.month.total.cost_usd, ov.month.to, ov.budget.monthly_usd) {
            o.push(forecast_line(&f, &ov.budget));
        }
    }
    o.push(budget_line(
        &ov.budget,
        ov.today.total.cost_usd,
        ov.month.total.cost_usd,
    ));
    if !ov.history_off {
        if let Some(c) = cache_line(&ov.month.total) {
            o.push(c.replacen("came from the cache", "came from the cache this month", 1));
        }
        if ov.week.total.calls > 0 {
            bars(&ov.week.days, &mut o);
        }
        top_sessions(
            "Most expensive sessions this month",
            &ov.month.sessions,
            &mut o,
        );
        top_rows("This month by model", &ov.month.models, &mut o);
        if ov.month.projects.len() > 1 {
            top_rows("This month by project", &ov.month.projects, &mut o);
        }
        if ov.month.total.unpriced {
            o.push(format!(
                "  {DIM}+ some models have no known price; add them under \"pricing\" in settings.json{RESET}"
            ));
        }
    }
    server_lines(&ov.server, &mut o);
    o.push(String::new());
    o.push(format!(
        "  {DIM}more: /usage 30d · /usage last-month · /usage all · /usage budget · /usage team · vmax usage --csv{RESET}"
    ));
    o.join("\n")
}

fn server_lines(server: &Option<Result<Value, String>>, o: &mut Vec<String>) {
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
                            bar(frac, 24, pct_color(frac)),
                            format_usd(spent),
                            format_usd(limit),
                            frac * 100.0,
                            if frac >= 1.0 {
                                format!("  {YELLOW}used up: ask your administrator{RESET}")
                            } else {
                                format!("  {DIM}{} left{RESET}", format_usd((limit - spent).max(0.0)))
                            }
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
}

/// One period in detail (`/usage 30d`, `vmax usage 2026-11`).
pub fn render_range(s: &Summary) -> String {
    let mut o = vec![format!(
        "{BOLD}Usage{RESET} {DIM}· {} ({} – {}){RESET}",
        s.label,
        s.from.format("%d %b %Y"),
        s.to.format("%d %b %Y")
    )];
    if s.total.calls == 0 {
        o.push(format!("  {DIM}no model calls in this period{RESET}"));
        return o.join("\n");
    }
    o.push(period_line("Total", &s.total));
    if s.days.len() > 1 {
        o.push(format!(
            "  {:<13}{}/day over {}",
            "Average",
            format_usd(s.total.cost_usd / s.days.len() as f64),
            plural(s.days.len() as u64, "day")
        ));
    }
    if let Some(c) = cache_line(&s.total) {
        o.push(c);
    }
    if s.days.len() > 1 {
        bars(&s.days, &mut o);
    }
    top_sessions("Most expensive sessions", &s.sessions, &mut o);
    top_rows("By model", &s.models, &mut o);
    if s.projects.len() > 1 {
        top_rows("By project", &s.projects, &mut o);
    }
    if s.total.unpriced {
        o.push(format!(
            "  {DIM}+ some models have no known price; add them under \"pricing\" in settings.json{RESET}"
        ));
    }
    o.join("\n")
}

// ───────────────────────────── team server ─────────────────────────────

/// The team server whose gateway these settings use, and the token for it.
fn server_target(s: &Settings) -> Option<(String, String)> {
    s.providers.iter().find_map(|(name, cfg)| {
        let url = cfg.base_url.as_deref()?;
        let i = url.find("/gw/")?;
        let (token, _) = vmax_core::credentials::resolve_cfg(name, cfg)?;
        Some((url[..i].to_string(), token))
    })
}

async fn server_get(s: &Settings, path: &str) -> Option<Result<Value, String>> {
    let (base, token) = server_target(s)?;
    let go = async {
        let c = vmax_core::net::client_builder()
            .map_err(|e| e.to_string())?
            .timeout(std::time::Duration::from_secs(8))
            .build()
            .map_err(|e| e.to_string())?;
        let r = c
            .get(format!("{base}{path}"))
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

/// This person's spend and budget on the team server, if models come through one.
pub async fn server_usage(s: &Settings) -> Option<Result<Value, String>> {
    server_get(s, "/api/usage").await
}

pub fn render_team(v: &Value) -> String {
    let mut o = vec![format!(
        "{BOLD}Team usage{RESET} {DIM}· this month, on the team server{RESET}"
    )];
    let users = v["users"].as_array().cloned().unwrap_or_default();
    let total: f64 = users
        .iter()
        .filter_map(|u| u["month"]["cost_usd"].as_f64())
        .sum();
    let org: f64 = users
        .iter()
        .filter_map(|u| u["month"]["org_cost_usd"].as_f64())
        .sum();
    o.push(format!(
        "  {:<13}{BOLD}{:>9}{RESET}   {DIM}{} on the organisation's keys · {}{RESET}",
        "Total",
        format_usd(total),
        format_usd(org),
        plural(users.len() as u64, "person").replace("persons", "people")
    ));
    o.push(String::new());
    let max = users
        .iter()
        .filter_map(|u| u["month"]["cost_usd"].as_f64())
        .fold(0.0, f64::max);
    for u in &users {
        let m = &u["month"];
        let cost = m["cost_usd"].as_f64().unwrap_or(0.0);
        let limit = u["limit_usd"].as_f64();
        let org = m["org_cost_usd"].as_f64().unwrap_or(0.0);
        let name = u["username"].as_str().unwrap_or("?");
        let frac = if max > 0.0 { cost / max } else { 0.0 };
        let of_budget = match limit {
            Some(l) if l > 0.0 => {
                let f = org / l;
                format!(
                    "{}{:.0}% of {}{RESET}",
                    pct_color(f),
                    f * 100.0,
                    format_usd(l)
                )
            }
            _ if u["key_mode"] == "own" => format!("{DIM}own keys{RESET}"),
            _ => format!("{DIM}no limit{RESET}"),
        };
        o.push(format!(
            "    {:<30} {}  {:>9}  {of_budget}  {DIM}{}{}{RESET}",
            truncate(name, 30),
            bar(frac, 16, CYAN),
            format_usd(cost),
            plural(m["calls"].as_u64().unwrap_or(0), "call"),
            if u["active"] == false {
                " · disabled"
            } else {
                ""
            },
        ));
    }
    let models: Vec<Row> = v["models"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| Row {
            name: m["model"].as_str().unwrap_or("?").to_string(),
            cost_usd: m["cost_usd"].as_f64().unwrap_or(0.0),
            tokens: m["tokens"].as_u64().unwrap_or(0),
            calls: m["calls"].as_u64().unwrap_or(0),
        })
        .collect();
    top_rows("By model", &models, &mut o);
    o.join("\n")
}

// ───────────────────────────── commands ─────────────────────────────

fn overview_blocking(s: &Settings, now: DateTime<Local>) -> (Summary, Summary, Summary) {
    let today = now.date_naive();
    let month = parse_range("month", today).unwrap();
    let week = parse_range("week", today).unwrap();
    let window = Range {
        from: month.from.min(week.from),
        to: today,
        label: String::new(),
    };
    let recs = load(s, &window);
    let mut m = summarize(&recs, &month, s);
    add_previews(&mut m, 5);
    (
        summarize(&recs, &parse_range("today", today).unwrap(), s),
        summarize(&recs, &week, s),
        m,
    )
}

const HELP: &str = "/usage                 this session, today, the last 7 days and this month
/usage <period>        today · yesterday · week · month · last-month · all · 30d · 2026-11
/usage budget          your limits; budget daily <usd> · monthly <usd> · warn <percent> · off · allow
/usage team            everyone's spend this month (team-server administrators)
vmax usage [<period>] [--json | --csv]   the same from a shell, or exported";

/// Everything `/usage …` can do in a session.
pub async fn command(args: &str, s: &Settings, tracker: &Tracker, budget: &Budget) -> String {
    let args = args.trim();
    let (head, rest) = args
        .split_once(char::is_whitespace)
        .map(|(a, b)| (a, b.trim()))
        .unwrap_or((args, ""));
    match head {
        "" => {
            let (cost, unpriced) = tracker.cost();
            let u = tracker.total_usage();
            let s2 = s.clone();
            let history_off = !s.usage_log.enabled;
            let (today, week, month) =
                tokio::task::spawn_blocking(move || overview_blocking(&s2, Local::now()))
                    .await
                    .expect("usage summary");
            render_overview(&Overview {
                session: Some((cost, unpriced, u.input_tokens, u.output_tokens)),
                today,
                week,
                month,
                budget: budget.settings(),
                history_off,
                server: server_usage(s).await,
            })
        }
        "help" | "-h" | "--help" => HELP.to_string(),
        "budget" => budget_command(rest, budget),
        "team" => match server_get(s, "/api/usage/team").await {
            None => format!(
                "{DIM}/usage team needs a team server: sign in with `vmax login --server <address>`{RESET}"
            ),
            Some(Err(e)) => format!("{YELLOW}Team server: {e}{RESET}"),
            Some(Ok(v)) => render_team(&v),
        },
        _ => match parse_range(args, Local::now().date_naive()) {
            Err(e) => format!("{RED}{e}{RESET}\n{DIM}{HELP}{RESET}"),
            Ok(r) => {
                let s2 = s.clone();
                tokio::task::spawn_blocking(move || {
                    let mut sum = summarize(&load(&s2, &r), &r, &s2);
                    add_previews(&mut sum, 5);
                    render_range(&sum)
                })
                .await
                .expect("usage summary")
            }
        },
    }
}

fn parse_usd(s: &str) -> Result<f64> {
    let v: f64 = s
        .trim()
        .trim_start_matches('$')
        .parse()
        .map_err(|_| anyhow::anyhow!("'{s}' is not an amount in USD"))?;
    if !(v > 0.0 && v < 1e7) {
        bail!("choose an amount above $0");
    }
    Ok(v)
}

/// Apply a `/usage budget …` change to `cfg`; `None` means show the current limits.
pub fn budget_change(args: &str, cfg: &BudgetSettings) -> Result<Option<BudgetSettings>> {
    let w: Vec<&str> = args.split_whitespace().collect();
    let mut c = cfg.clone();
    match w.as_slice() {
        [] => return Ok(None),
        ["daily", "off"] => c.daily_usd = None,
        ["monthly", "off"] => c.monthly_usd = None,
        ["daily", v] => c.daily_usd = Some(parse_usd(v)?),
        ["monthly", v] => c.monthly_usd = Some(parse_usd(v)?),
        ["warn", v] => {
            let p: f64 = v
                .trim_end_matches('%')
                .parse()
                .map_err(|_| anyhow::anyhow!("'{v}' is not a percentage"))?;
            if !(1.0..=100.0).contains(&p) {
                bail!("choose a warning level between 1% and 100%");
            }
            c.warn_at = p / 100.0;
        }
        ["off"] => {
            c.daily_usd = None;
            c.monthly_usd = None;
        }
        _ => bail!(
            "use: /usage budget daily <usd> · monthly <usd> · daily off · monthly off · warn <percent> · off · allow"
        ),
    }
    Ok(Some(c))
}

fn save_budget(cfg: &BudgetSettings) -> Result<()> {
    let mut v = crate::login::read_settings_json()?;
    if cfg.is_set() || (cfg.warn_at - 0.8).abs() > 1e-9 {
        v["budget"] = serde_json::to_value(cfg)?;
    } else if let Some(m) = v.as_object_mut() {
        m.remove("budget");
    }
    crate::login::write_settings_json(&v)
}

fn budget_command(args: &str, budget: &Budget) -> String {
    if args == "allow" {
        budget.allow_over();
        return format!(
            "{GREEN}✓{RESET} going over is allowed for the rest of today and this month, in this session"
        );
    }
    let show = |b: &Budget| {
        let cfg = b.settings();
        let sp = b.spent();
        let mut o = vec![budget_line(&cfg, sp.today, sp.month)];
        if cfg.is_set() {
            o.push(format!(
                "  {DIM}warns at {:.0}% · stops before the next request at 100% · /usage budget allow keeps going{RESET}",
                cfg.warn_at * 100.0
            ));
        }
        o.join("\n")
    };
    match budget_change(args, &budget.settings()) {
        Err(e) => format!("{RED}{e}{RESET}"),
        Ok(None) => show(budget),
        Ok(Some(cfg)) => {
            let saved = save_budget(&cfg);
            budget.set_settings(cfg);
            match saved {
                Ok(()) => format!(
                    "{GREEN}✓{RESET} saved to ~/.vmax/settings.json\n{}",
                    show(budget)
                ),
                Err(e) => format!(
                    "{YELLOW}changed for this session, but couldn't save it: {e}{RESET}\n{}",
                    show(budget)
                ),
            }
        }
    }
}

// ───────────────────────────── `vmax usage` ─────────────────────────────

fn csv_field(s: &str) -> String {
    // Quote when needed, and keep spreadsheet formulas from running.
    let s = if s.starts_with(['=', '+', '-', '@']) {
        format!("'{s}")
    } else {
        s.to_string()
    };
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

/// One line per model call, for spreadsheets.
pub fn to_csv(records: &[Value], range: &Range) -> String {
    let cols = [
        "ts",
        "session",
        "project",
        "agent",
        "model",
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
        "cost_usd",
    ];
    let mut out = cols.join(",") + "\n";
    for v in records {
        if v["event"] != "model_call" {
            continue;
        }
        let day = v["ts"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Local).date_naive());
        if !day.is_some_and(|d| d >= range.from && d <= range.to) {
            continue;
        }
        let row: Vec<String> = cols
            .iter()
            .map(|c| match &v[*c] {
                Value::String(s) => csv_field(s),
                Value::Null => String::new(),
                x => x.to_string(),
            })
            .collect();
        out += &(row.join(",") + "\n");
    }
    out
}

/// `vmax usage [<period>] [--json | --csv]`.
pub fn cli(s: &Settings, period: Option<&str>, json_out: bool, csv: bool) -> Result<String> {
    let now = Local::now();
    if period.is_none() && !json_out && !csv {
        let (today, week, month) = overview_blocking(s, now);
        return Ok(render_overview(&Overview {
            session: None,
            today,
            week,
            month,
            budget: s.budget.clone(),
            history_off: !s.usage_log.enabled,
            server: None,
        }));
    }
    let r = parse_range(period.unwrap_or("month"), now.date_naive())?;
    let recs = load(s, &r);
    if csv {
        return Ok(to_csv(&recs, &r));
    }
    let mut sum = summarize(&recs, &r, s);
    if json_out {
        add_previews(&mut sum, 10);
        let f = (r.label == "this month")
            .then(|| forecast(sum.total.cost_usd, r.to, s.budget.monthly_usd))
            .flatten();
        return Ok(serde_json::to_string_pretty(&json!({
            "summary": sum,
            "forecast": f,
            "budget": s.budget,
        }))?);
    }
    add_previews(&mut sum, 5);
    Ok(render_range(&sum))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn call(ts: DateTime<Local>, session: &str, model: &str, cost: Option<f64>) -> Value {
        json!({"ts": ts.with_timezone(&Utc).to_rfc3339(), "event": "model_call", "session": session,
               "model": model, "project": "app", "input_tokens": 1000, "cache_read_tokens": 800,
               "cache_write_tokens": 100, "output_tokens": 50, "cost_usd": cost})
    }

    #[test]
    fn parses_periods() {
        let t = d("2026-12-10");
        assert_eq!(parse_range("today", t).unwrap().from, t);
        assert_eq!(parse_range("week", t).unwrap().from, d("2026-12-04"));
        assert_eq!(parse_range("30d", t).unwrap().from, d("2026-11-11"));
        let m = parse_range("month", t).unwrap();
        assert_eq!((m.from, m.to), (d("2026-12-01"), t));
        let lm = parse_range("last-month", t).unwrap();
        assert_eq!((lm.from, lm.to), (d("2026-11-01"), d("2026-11-30")));
        let nov = parse_range("2026-11", t).unwrap();
        assert_eq!(
            (nov.from, nov.to, nov.label.as_str()),
            (d("2026-11-01"), d("2026-11-30"), "November 2026")
        );
        assert_eq!(parse_range("2026-12", t).unwrap().to, t);
        assert!(parse_range("2027-01", t).is_err());
        assert!(parse_range("0d", t).is_err());
        assert!(parse_range("fortnight", t).is_err());
    }

    #[test]
    fn sums_a_period_with_cache_savings_and_sessions() {
        let now = Local.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap();
        let recs = vec![
            call(
                now - Duration::hours(1),
                "a",
                "anthropic/claude-sonnet-5-5",
                Some(1.0),
            ),
            call(
                now - Duration::hours(2),
                "a",
                "anthropic/claude-sonnet-5-5",
                Some(0.5),
            ),
            call(now - Duration::days(3), "b", "openai/gpt-5.5", Some(2.0)),
            call(now - Duration::days(40), "c", "openai/gpt-5.5", Some(9.0)), // outside
            json!({"ts": now.with_timezone(&Utc).to_rfc3339(), "event": "tool_result", "session": "a"}),
            call(now - Duration::hours(3), "e", "ollama/llama", None),
        ];
        let s = Settings::default();
        let r = parse_range("week", now.date_naive()).unwrap();
        let sum = summarize(&recs, &r, &s);
        assert_eq!(sum.total.calls, 4);
        assert!((sum.total.cost_usd - 3.5).abs() < 1e-9);
        assert!(sum.total.unpriced);
        assert_eq!(sum.total.sessions, 3);
        // cached tokens are part of the prompt tokens, not added on top
        assert_eq!(sum.total.input_tokens, 4000);
        assert!((sum.total.cache_hit().unwrap() - 0.8).abs() < 1e-9);
        // sonnet 5.5: 800 reads save 1.90/M each, 100 writes cost 0.50/M extra → 0.00147 per call
        // gpt-5.5: 800 * 4.50/M - 0 (write price = input) → 0.0036
        assert!(
            (sum.total.cache_saved_usd - (2.0 * 0.00147 + 0.0036)).abs() < 1e-9,
            "{}",
            sum.total.cache_saved_usd
        );
        assert_eq!(sum.days.len(), 7);
        assert_eq!(sum.sessions[0].id, "b");
        assert_eq!(sum.sessions[1].id, "a");
        assert_eq!(sum.sessions[1].calls, 2);
        assert_eq!(sum.models[0].name, "openai/gpt-5.5");
        let all = summarize(&recs, &parse_range("all", now.date_naive()).unwrap(), &s);
        assert_eq!(all.total.calls, 5);
        assert_eq!(all.from, (now - Duration::days(40)).date_naive());
    }

    #[test]
    fn forecasts_the_month() {
        let f = forecast(20.0, d("2026-12-10"), Some(50.0)).unwrap();
        assert!((f.per_day_usd - 2.0).abs() < 1e-9);
        assert!((f.month_end_usd - 62.0).abs() < 1e-9);
        assert_eq!(f.budget_runs_out, Some(d("2026-12-25")));
        assert_eq!(
            forecast(20.0, d("2026-12-10"), Some(100.0))
                .unwrap()
                .budget_runs_out,
            None
        );
        assert!(forecast(0.0, d("2026-12-10"), None).is_none());
    }

    #[test]
    fn budget_commands() {
        let c = BudgetSettings::default();
        assert!(budget_change("", &c).unwrap().is_none());
        let c = budget_change("daily 5", &c).unwrap().unwrap();
        assert_eq!(c.daily_usd, Some(5.0));
        let c = budget_change("monthly $100", &c).unwrap().unwrap();
        assert_eq!(c.monthly_usd, Some(100.0));
        let c = budget_change("warn 70%", &c).unwrap().unwrap();
        assert!((c.warn_at - 0.7).abs() < 1e-9);
        let c = budget_change("daily off", &c).unwrap().unwrap();
        assert_eq!((c.daily_usd, c.monthly_usd), (None, Some(100.0)));
        assert!(!budget_change("off", &c).unwrap().unwrap().is_set());
        assert!(budget_change("daily -3", &c).is_err());
        assert!(budget_change("daily lots", &c).is_err());
        assert!(budget_change("warn 150", &c).is_err());
        assert!(budget_change("weekly 5", &c).is_err());
    }

    #[test]
    fn renders_the_overview_and_a_range() {
        let now = Local::now();
        let s = Settings::default();
        let recs = vec![call(now, "a", "anthropic/claude-sonnet-5-5", Some(0.25))];
        let t = now.date_naive();
        let sum = |p: &str| summarize(&recs, &parse_range(p, t).unwrap(), &s);
        let server = json!({"user": "asha", "budget": {"limit_usd": 50.0, "spent_usd": 12.5, "key_mode": "org"}, "days": []});
        let text = render_overview(&Overview {
            session: Some((0.25, false, 1000, 50)),
            today: sum("today"),
            week: sum("week"),
            month: sum("month"),
            budget: BudgetSettings {
                daily_usd: Some(1.0),
                monthly_usd: None,
                warn_at: 0.8,
            },
            history_off: false,
            server: Some(Ok(server)),
        });
        for want in [
            "This session",
            "Today",
            "Last 7 days",
            "This month",
            "Forecast",
            "Budget",
            "$0.25 of $1.00",
            "Cache",
            "Most expensive sessions",
            "anthropic/claude-sonnet-5-5",
            "Team server",
            "$12.50 of $50.00 (25%)",
            "$37.50 left",
            "/usage 30d",
        ] {
            assert!(text.contains(want), "missing {want:?} in\n{text}");
        }
        let r = render_range(&sum("30d"));
        assert!(
            r.contains("the last 30 days") && r.contains("Average") && r.contains("By model"),
            "{r}"
        );
        assert!(
            render_range(&summarize(&[], &parse_range("yesterday", t).unwrap(), &s))
                .contains("no model calls")
        );
    }

    #[test]
    fn renders_the_team() {
        let v = json!({"users": [
            {"username": "asha@acme.com", "active": true, "key_mode": "org", "limit_usd": 50.0,
             "month": {"calls": 10, "cost_usd": 40.0, "org_cost_usd": 40.0}},
            {"username": "tim@acme.com", "active": false, "key_mode": "own", "limit_usd": null,
             "month": {"calls": 2, "cost_usd": 1.0, "org_cost_usd": 0.0}}],
            "models": [{"model": "anthropic/claude-x", "calls": 12, "cost_usd": 41.0, "tokens": 9000}]});
        let t = render_team(&v);
        for want in [
            "$41.00",
            "2 people",
            "asha@acme.com",
            "80% of $50.00",
            "own keys",
            "disabled",
            "anthropic/claude-x",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
    }

    #[test]
    fn csv_escapes_and_filters() {
        let now = Local::now();
        let mut v = call(now, "a", "m", Some(0.1));
        v["project"] = json!("=cmd|' /C calc'!A0, \"x\"");
        let csv = to_csv(
            &[v, call(now - Duration::days(400), "b", "m", Some(1.0))],
            &parse_range("today", now.date_naive()).unwrap(),
        );
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 2, "{csv}");
        assert!(lines[0].starts_with("ts,session,project"));
        assert!(
            lines[1].contains("\"'=cmd|' /C calc'!A0, \"\"x\"\"\""),
            "{csv}"
        );
    }

    #[test]
    fn finds_the_team_server_from_gateway_providers() {
        let mut s = Settings::default();
        assert!(server_target(&s).is_none());
        let cfg: vmax_core::config::ProviderConfig = serde_json::from_value(json!({
            "kind": "anthropic", "base_url": "https://vmax.example.com/gw/anthropic", "api_key_env": "VMAX_TEST_USAGE_TOKEN"
        }))
        .unwrap();
        s.providers.insert("anthropic".into(), cfg);
        std::env::set_var("VMAX_TEST_USAGE_TOKEN", "vcli-abc");
        assert_eq!(
            server_target(&s),
            Some(("https://vmax.example.com".into(), "vcli-abc".into()))
        );
        std::env::remove_var("VMAX_TEST_USAGE_TOKEN");
    }
}
