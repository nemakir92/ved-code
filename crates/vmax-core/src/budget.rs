//! Your own spending limits: a daily and/or monthly budget in USD, checked before every model
//! request (by the lead and by every teammate or subagent of the session).
//!
//! Spend is read from the local usage log (`~/.vmax/usage`), so it covers every session on this
//! computer, not just the open one; when the log is off, only this session's spend counts. At
//! `warn_at` (80% by default) you get one notice per day / month; at 100% the agent stops before
//! the next request until you allow going over for the rest of that day / month
//! (`/usage budget allow`) or raise the limit.

use chrono::{DateTime, Datelike, Duration, Local};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::config::Settings;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetSettings {
    /// Most you want to spend per day (local time), in USD.
    #[serde(default)]
    pub daily_usd: Option<f64>,
    /// Most you want to spend per calendar month (local time), in USD.
    #[serde(default)]
    pub monthly_usd: Option<f64>,
    /// Fraction of a limit at which you get a warning (0.8 = 80%).
    #[serde(default = "default_warn")]
    pub warn_at: f64,
}

fn default_warn() -> f64 {
    0.8
}

impl Default for BudgetSettings {
    fn default() -> Self {
        Self {
            daily_usd: None,
            monthly_usd: None,
            warn_at: default_warn(),
        }
    }
}

impl BudgetSettings {
    pub fn is_set(&self) -> bool {
        self.daily_usd.is_some_and(|v| v > 0.0) || self.monthly_usd.is_some_and(|v| v > 0.0)
    }
}

/// What model calls cost today and this month (local time).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Spent {
    pub today: f64,
    pub month: f64,
}

/// Sum the priced model calls in the usage log at `dir` for today and this month (local time).
pub fn spent_in_log(dir: &Path, now: DateTime<Local>) -> Spent {
    let today = now.date_naive();
    let month_start = today.with_day(1).unwrap_or(today);
    // Files are named by UTC month; a local month can begin in the previous UTC month.
    let mut names = vec![format!("usage-{}.jsonl", now.naive_utc().format("%Y-%m"))];
    let earlier = (now - Duration::days(2))
        .naive_utc()
        .format("%Y-%m")
        .to_string();
    let prev = month_start
        .pred_opt()
        .map(|d| d.format("%Y-%m").to_string())
        .unwrap_or_default();
    for n in [earlier, prev] {
        let f = format!("usage-{n}.jsonl");
        if !names.contains(&f) {
            names.push(f);
        }
    }
    let mut s = Spent::default();
    for n in names {
        let Ok(f) = std::fs::File::open(dir.join(n)) else {
            continue;
        };
        for line in BufReader::new(f).lines().map_while(Result::ok) {
            if !line.contains("\"model_call\"") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            let (Some(c), Some(ts)) = (v["cost_usd"].as_f64(), v["ts"].as_str()) else {
                continue;
            };
            let Ok(t) = DateTime::parse_from_rfc3339(ts) else {
                continue;
            };
            let d = t.with_timezone(&Local).date_naive();
            if d > today || d < month_start.min(today) {
                continue;
            }
            if v["event"] != "model_call" {
                continue;
            }
            s.month += c;
            if d == today {
                s.today += c;
            }
        }
    }
    s
}

pub enum Verdict {
    Ok,
    /// Crossed the warning level: tell the person once.
    Warn(String),
    /// Over a limit: stop before the next request.
    Stop(String),
}

#[derive(Default)]
struct State {
    read_at: Option<Instant>,
    day: String,
    base: Spent,
    /// Spent by this process since the log was last read.
    own: f64,
    warned: HashSet<String>,
    allowed: HashSet<String>,
}

pub struct Budget {
    cfg: Mutex<BudgetSettings>,
    dir: Option<PathBuf>,
    st: Mutex<State>,
}

/// How long a reading of the usage log is reused before it is read again.
const REREAD_SECS: u64 = 20;

impl Budget {
    pub fn new(cfg: BudgetSettings, dir: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            cfg: Mutex::new(cfg),
            dir,
            st: Mutex::default(),
        })
    }

    pub fn from_settings(s: &Settings) -> Arc<Self> {
        let dir = s.usage_log.enabled.then(|| crate::audit::usage_dir(s));
        Self::new(s.budget.clone(), dir)
    }

    pub fn settings(&self) -> BudgetSettings {
        self.cfg.lock().unwrap().clone()
    }

    /// Change the limits for the rest of this session (the caller saves them to settings.json).
    pub fn set_settings(&self, cfg: BudgetSettings) {
        *self.cfg.lock().unwrap() = cfg;
        self.st.lock().unwrap().warned.clear();
    }

    /// Count a model call made by this process (the usage log catches up on the next read).
    pub fn add(&self, usd: f64) {
        if usd > 0.0 {
            self.st.lock().unwrap().own += usd;
        }
    }

    pub fn spent(&self) -> Spent {
        self.spent_at(Local::now())
    }

    fn spent_at(&self, now: DateTime<Local>) -> Spent {
        let mut st = self.st.lock().unwrap();
        let day = now.format("%Y-%m-%d").to_string();
        let stale = st
            .read_at
            .is_none_or(|t| t.elapsed().as_secs() >= REREAD_SECS)
            || st.day != day;
        if stale {
            if let Some(dir) = &self.dir {
                st.base = spent_in_log(dir, now);
                st.own = 0.0;
            } else if st.day != day {
                // No log: only this process counts, and a new day starts from zero.
                if st.day.get(..7) != day.get(..7) {
                    st.base.month = 0.0;
                } else {
                    st.base.month += st.own;
                }
                st.base.today = 0.0;
                st.own = 0.0;
            }
            st.read_at = Some(Instant::now());
            st.day = day;
        }
        Spent {
            today: st.base.today + st.own,
            month: st.base.month + st.own,
        }
    }

    /// Keep going past the limits reached so far, for the rest of the current day / month.
    pub fn allow_over(&self) {
        let now = Local::now();
        let mut st = self.st.lock().unwrap();
        st.allowed.insert(format!("day {}", now.format("%Y-%m-%d")));
        st.allowed.insert(format!("month {}", now.format("%Y-%m")));
    }

    pub fn check(&self) -> Verdict {
        self.check_at(Local::now())
    }

    fn check_at(&self, now: DateTime<Local>) -> Verdict {
        let cfg = self.settings();
        if !cfg.is_set() {
            return Verdict::Ok;
        }
        let s = self.spent_at(now);
        let limits = [
            (
                "daily",
                "today",
                cfg.daily_usd,
                s.today,
                format!("day {}", now.format("%Y-%m-%d")),
            ),
            (
                "monthly",
                "this month",
                cfg.monthly_usd,
                s.month,
                format!("month {}", now.format("%Y-%m")),
            ),
        ];
        let mut st = self.st.lock().unwrap();
        let mut warn = None;
        for (kind, when, limit, spent, key) in limits {
            let Some(limit) = limit.filter(|l| *l > 0.0) else {
                continue;
            };
            let usd = crate::pricing::format_usd;
            if spent >= limit {
                if st.allowed.contains(&key) {
                    continue;
                }
                return Verdict::Stop(format!(
                    "Stopped: {} spent {when}, which reaches your {kind} budget of {}. \
                     Run `/usage budget allow` to keep going {when}, or change the limit with \
                     `/usage budget {} <usd>`.",
                    usd(spent),
                    usd(limit),
                    if kind == "daily" { "daily" } else { "monthly" },
                ));
            }
            if spent >= limit * cfg.warn_at && warn.is_none() && st.warned.insert(key) {
                warn = Some(format!(
                    "{} spent {when}: {:.0}% of your {kind} budget of {}.",
                    usd(spent),
                    spent / limit * 100.0,
                    usd(limit)
                ));
            }
        }
        warn.map(Verdict::Warn).unwrap_or(Verdict::Ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::io::Write;

    fn log(dir: &Path, rows: &[(DateTime<Local>, f64)]) {
        std::fs::create_dir_all(dir).unwrap();
        for (t, c) in rows {
            let name = format!("usage-{}.jsonl", t.naive_utc().format("%Y-%m"));
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(name))
                .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({"ts": t.to_rfc3339(), "event": "model_call", "cost_usd": c})
            )
            .unwrap();
        }
    }

    #[test]
    fn reads_today_and_month_from_the_log() {
        let dir = std::env::temp_dir().join(format!("vmax-budget-{}", uuid::Uuid::new_v4()));
        let now = Local.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap();
        log(
            &dir,
            &[
                (now - Duration::hours(2), 1.0),
                (now - Duration::days(3), 2.0),
                (
                    Local.with_ymd_and_hms(2026, 11, 30, 12, 0, 0).unwrap(),
                    50.0,
                ),
                (Local.with_ymd_and_hms(2026, 12, 1, 0, 30, 0).unwrap(), 0.5),
            ],
        );
        let s = spent_in_log(&dir, now);
        assert!((s.today - 1.0).abs() < 1e-9, "{s:?}");
        assert!((s.month - 3.5).abs() < 1e-9, "{s:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn warns_once_then_stops_until_allowed() {
        let b = Budget::new(
            BudgetSettings {
                daily_usd: Some(10.0),
                monthly_usd: None,
                warn_at: 0.8,
            },
            None,
        );
        let now = Local::now();
        assert!(matches!(b.check_at(now), Verdict::Ok));
        b.add(8.5);
        assert!(matches!(b.check_at(now), Verdict::Warn(ref m) if m.contains("85%")));
        assert!(
            matches!(b.check_at(now), Verdict::Ok),
            "warns only once a day"
        );
        b.add(2.0);
        assert!(
            matches!(b.check_at(now), Verdict::Stop(ref m) if m.contains("daily budget of $10.00"))
        );
        b.allow_over();
        assert!(matches!(b.check_at(now), Verdict::Ok));
    }

    #[test]
    fn no_limits_means_no_checks() {
        let b = Budget::new(BudgetSettings::default(), None);
        b.add(1e6);
        assert!(matches!(b.check(), Verdict::Ok));
    }
}
