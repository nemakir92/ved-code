//! `venus daemon`: scheduled background jobs. Each job runs a headless session on a schedule
//! (`every 30m` or a cron line), logs the result and notifies you (Slack/Discord webhook,
//! desktop notification, or any command).
//!
//! Unattended runs never get approval: by default a job runs in read-only plan mode, and anything
//! more needs an explicit mode and allow-rules on the job.

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Datelike, Duration as CDuration, Local, Timelike};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::term::{BOLD, DIM, GREEN, RED, RESET, YELLOW};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Job {
    pub name: String,
    pub cwd: PathBuf,
    pub prompt: String,
    /// "every 30m" / "every 2h" / "every 1d", or a 5-field cron line ("0 9 * * 1-5"), local time.
    pub schedule: String,
    #[serde(default)]
    pub model: Option<String>,
    /// plan (default, read-only) | default | accept-edits | bypass
    #[serde(default = "default_mode")]
    pub permission_mode: String,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default = "default_turns")]
    pub max_turns: usize,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub notify: Notify,
    #[serde(default = "yes")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Notify {
    /// always | failure | change (result differs from the last run) | never
    #[serde(default = "default_on")]
    pub on: String,
    /// Slack / Discord / Teams-style incoming webhook (POSTed {"text", "content"}).
    #[serde(default)]
    pub webhook: Option<String>,
    #[serde(default)]
    pub desktop: bool,
    /// Shell command run with VENUS_JOB, VENUS_STATUS, VENUS_RESULT in its environment.
    #[serde(default)]
    pub command: Option<String>,
}

fn default_mode() -> String {
    "plan".into()
}
fn default_turns() -> usize {
    40
}
fn default_timeout() -> u64 {
    1800
}
fn default_on() -> String {
    "always".into()
}
fn yes() -> bool {
    true
}

fn dir() -> PathBuf {
    venus_core::config::venus_home().join("daemon")
}
fn jobs_path() -> PathBuf {
    dir().join("jobs.json")
}
fn state_path() -> PathBuf {
    dir().join("state.json")
}
fn runs_dir(job: &str) -> PathBuf {
    dir().join("runs").join(job)
}

fn write_private(p: &Path, s: &str) -> Result<()> {
    use std::io::Write;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension("tmp");
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(&tmp)?.write_all(s.as_bytes())?;
    std::fs::rename(&tmp, p)?;
    Ok(())
}

pub fn load_jobs() -> Result<Vec<Job>> {
    match std::fs::read_to_string(jobs_path()) {
        Ok(s) => serde_json::from_str(&s).context("reading ~/.venus/daemon/jobs.json"),
        Err(_) => Ok(vec![]),
    }
}

fn save_jobs(j: &[Job]) -> Result<()> {
    write_private(&jobs_path(), &serde_json::to_string_pretty(j)?)
}

// ───────────────────────────── schedules ─────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum Schedule {
    Every(CDuration),
    Cron([Vec<u32>; 5]),
}

fn parse_field(f: &str, lo: u32, hi: u32) -> Result<Vec<u32>> {
    let mut out = vec![];
    for part in f.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (
                r,
                s.parse::<u32>()
                    .map_err(|_| anyhow!("bad step in '{part}'"))?,
            ),
            None => (part, 1),
        };
        if step == 0 {
            bail!("step 0 in '{part}'");
        }
        let (a, b) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            (a.parse()?, b.parse()?)
        } else {
            let v: u32 = range
                .parse()
                .map_err(|_| anyhow!("bad cron value '{range}'"))?;
            (v, if part.contains('/') { hi } else { v })
        };
        if a < lo || b > hi || a > b {
            bail!("'{part}' is outside {lo}-{hi}");
        }
        out.extend((a..=b).step_by(step as usize));
    }
    out.sort();
    out.dedup();
    Ok(out)
}

pub fn parse_schedule(s: &str) -> Result<Schedule> {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix("every ") {
        let rest = rest.trim();
        let (num, unit) = rest.split_at(
            rest.find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len()),
        );
        let n: i64 = num
            .parse()
            .map_err(|_| anyhow!("'every' needs a number, e.g. every 30m"))?;
        let d = match unit.trim() {
            "m" | "min" | "mins" | "minutes" => CDuration::minutes(n),
            "h" | "hour" | "hours" => CDuration::hours(n),
            "d" | "day" | "days" => CDuration::days(n),
            u => bail!("unknown unit '{u}' (use m, h or d)"),
        };
        if d < CDuration::minutes(1) {
            bail!("the shortest interval is 1 minute");
        }
        return Ok(Schedule::Every(d));
    }
    let f: Vec<&str> = s.split_whitespace().collect();
    if f.len() != 5 {
        bail!("use 'every 30m' or a 5-field cron line like '0 9 * * 1-5' (minute hour day month weekday)");
    }
    // Sunday is 0 or 7.
    let mut dow: Vec<u32> = parse_field(f[4], 0, 7)?
        .into_iter()
        .map(|d| d % 7)
        .collect();
    dow.sort();
    dow.dedup();
    Ok(Schedule::Cron([
        parse_field(f[0], 0, 59)?,
        parse_field(f[1], 0, 23)?,
        parse_field(f[2], 1, 31)?,
        parse_field(f[3], 1, 12)?,
        dow,
    ]))
}

impl Schedule {
    /// The first run time strictly after `after` (given the last run, for intervals).
    pub fn next(
        &self,
        after: DateTime<Local>,
        last: Option<DateTime<Local>>,
    ) -> Option<DateTime<Local>> {
        match self {
            Schedule::Every(d) => Some(match last {
                Some(l) if l + *d > after => l + *d,
                Some(_) => after + CDuration::seconds(1),
                None => after + CDuration::seconds(5),
            }),
            Schedule::Cron([mi, h, dom, mon, dow]) => {
                let dom_any = dom.len() == 31;
                let dow_any = dow.len() == 7;
                let mut t = (after + CDuration::minutes(1))
                    .with_second(0)?
                    .with_nanosecond(0)?;
                for _ in 0..(366 * 24 * 60) {
                    let day_ok = {
                        let d = dom.contains(&t.day());
                        let w = dow.contains(&t.weekday().num_days_from_sunday());
                        // Classic cron: when both are restricted, either may match.
                        match (dom_any, dow_any) {
                            (true, true) => true,
                            (false, true) => d,
                            (true, false) => w,
                            (false, false) => d || w,
                        }
                    };
                    if !mon.contains(&t.month()) || !day_ok {
                        t = (t + CDuration::days(1)).with_hour(0)?.with_minute(0)?;
                        continue;
                    }
                    if !h.contains(&t.hour()) {
                        t = (t + CDuration::hours(1)).with_minute(0)?;
                        continue;
                    }
                    if mi.contains(&t.minute()) {
                        return Some(t);
                    }
                    t += CDuration::minutes(1);
                }
                None
            }
        }
    }
}

// ───────────────────────────── running a job ─────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub job: String,
    pub started: String,
    pub seconds: f64,
    pub ok: bool,
    pub result: String,
    pub cost_usd: Option<f64>,
}

pub async fn run_job(job: &Job) -> RunRecord {
    let started = Local::now();
    let t0 = std::time::Instant::now();
    let mut cmd =
        tokio::process::Command::new(std::env::current_exe().unwrap_or_else(|_| "venus".into()));
    cmd.arg("-p")
        .arg(&job.prompt)
        .args([
            "--output-format",
            "json",
            "--permission-mode",
            &job.permission_mode,
        ])
        .args(["--max-turns", &job.max_turns.to_string()])
        .current_dir(&job.cwd)
        .env("VENUS_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(m) = &job.model {
        cmd.args(["-m", m]);
    }
    if !job.allowed_tools.is_empty() {
        cmd.arg("--allowed-tools").args(&job.allowed_tools);
    }
    let (ok, result, cost) = match cmd.spawn() {
        Err(e) => (false, format!("could not start venus: {e}"), None),
        Ok(child) => match tokio::time::timeout(
            Duration::from_secs(job.timeout_secs),
            child.wait_with_output(),
        )
        .await
        {
            Err(_) => (
                false,
                format!("timed out after {}s", job.timeout_secs),
                None,
            ),
            Ok(Err(e)) => (false, e.to_string(), None),
            Ok(Ok(o)) => {
                let out = String::from_utf8_lossy(&o.stdout);
                match out
                    .lines()
                    .rev()
                    .find(|l| l.starts_with('{'))
                    .and_then(|l| serde_json::from_str::<Value>(l).ok())
                {
                    Some(v) => (
                        !v["is_error"].as_bool().unwrap_or(true),
                        v["result"].as_str().unwrap_or("").to_string(),
                        v["total_cost_usd"].as_f64(),
                    ),
                    None => (
                        false,
                        String::from_utf8_lossy(&o.stderr).trim().to_string(),
                        None,
                    ),
                }
            }
        },
    };
    let rec = RunRecord {
        job: job.name.clone(),
        started: started.to_rfc3339(),
        seconds: t0.elapsed().as_secs_f64(),
        ok,
        result,
        cost_usd: cost,
    };
    let _ = save_run(&rec);
    rec
}

fn save_run(r: &RunRecord) -> Result<()> {
    let d = runs_dir(&r.job);
    std::fs::create_dir_all(&d)?;
    let name = format!("{}.json", r.started.replace(':', "-"));
    write_private(&d.join(name), &serde_json::to_string_pretty(r)?)?;
    // Keep the newest 50.
    let mut all: Vec<PathBuf> = std::fs::read_dir(&d)?.flatten().map(|e| e.path()).collect();
    all.sort();
    if all.len() > 50 {
        for p in &all[..all.len() - 50] {
            let _ = std::fs::remove_file(p);
        }
    }
    Ok(())
}

pub fn runs(job: &str) -> Vec<RunRecord> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(runs_dir(job))
        .map(|r| r.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    v.sort();
    v.iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .filter_map(|s| serde_json::from_str(&s).ok())
        .collect()
}

fn digest(s: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(s.trim().as_bytes()))
}

/// Send notifications for a finished run, as the job's settings say.
pub async fn notify(job: &Job, rec: &RunRecord, previous: Option<&RunRecord>) {
    let n = &job.notify;
    let send = match n.on.as_str() {
        "never" => false,
        "failure" => !rec.ok,
        "change" => previous
            .map(|p| digest(&p.result) != digest(&rec.result) || p.ok != rec.ok)
            .unwrap_or(true),
        _ => true,
    };
    if !send {
        return;
    }
    let status = if rec.ok { "ok" } else { "failed" };
    let short: String = rec.result.chars().take(3000).collect();
    let title = format!("venus · {} {}", job.name, if rec.ok { "✓" } else { "✗" });
    if let Some(url) = &n.webhook {
        let text = format!("*{title}*\n{short}");
        if let Ok(c) = venus_core::net::client_builder()
            .and_then(|b| Ok(b.timeout(Duration::from_secs(15)).build()?))
        {
            let _ = c
                .post(url)
                .json(
                    &json!({"text": text, "content": text.chars().take(1900).collect::<String>()}),
                )
                .send()
                .await;
        }
    }
    if n.desktop {
        let body: String = rec.result.chars().take(250).collect();
        let _ = if cfg!(target_os = "macos") {
            let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
            tokio::process::Command::new("osascript")
                .args([
                    "-e",
                    &format!(
                        "display notification \"{}\" with title \"{}\"",
                        esc(&body),
                        esc(&title)
                    ),
                ])
                .status()
                .await
        } else {
            tokio::process::Command::new("notify-send")
                .args([&title, &body])
                .status()
                .await
        };
    }
    if let Some(c) = &n.command {
        let _ = tokio::process::Command::new("/bin/sh")
            .args(["-c", c])
            .current_dir(&job.cwd)
            .env("VENUS_JOB", &job.name)
            .env("VENUS_STATUS", status)
            .env("VENUS_RESULT", &short)
            .stdin(Stdio::null())
            .status()
            .await;
    }
}

// ───────────────────────────── the scheduler ─────────────────────────────

#[derive(Default, Serialize, Deserialize)]
struct State {
    last_run: HashMap<String, String>,
}

fn load_state() -> State {
    std::fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
        || std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
}

pub async fn start() -> Result<i32> {
    let pidf = dir().join("daemon.pid");
    if let Some(pid) = std::fs::read_to_string(&pidf)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
    {
        if pid != std::process::id() && pid_alive(pid) {
            bail!("the daemon is already running (pid {pid})");
        }
    }
    write_private(&pidf, &std::process::id().to_string())?;
    eprintln!(
        "{BOLD}venus daemon{RESET} running (pid {}) · jobs in {}",
        std::process::id(),
        jobs_path().display()
    );
    let running: std::sync::Arc<tokio::sync::Mutex<std::collections::HashSet<String>>> =
        Default::default();
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
    loop {
        let jobs = load_jobs().unwrap_or_else(|e| {
            eprintln!("{RED}{e:#}{RESET}");
            vec![]
        });
        let mut state = load_state();
        let now = Local::now();
        for job in jobs.into_iter().filter(|j| j.enabled) {
            let Ok(sched) = parse_schedule(&job.schedule) else {
                continue;
            };
            let last = state
                .last_run
                .get(&job.name)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Local));
            // Due if the next time after the last run (or after start for new jobs) has passed.
            let base = last.unwrap_or(now - CDuration::seconds(30));
            let due = match sched.next(base, last) {
                Some(t) => t <= now,
                None => false,
            };
            if !due || running.lock().await.contains(&job.name) {
                continue;
            }
            state.last_run.insert(job.name.clone(), now.to_rfc3339());
            running.lock().await.insert(job.name.clone());
            let (running, sem) = (running.clone(), sem.clone());
            tokio::spawn(async move {
                let _p = sem.acquire_owned().await;
                let prev = runs(&job.name).pop();
                eprintln!(
                    "{DIM}{} running {}{RESET}",
                    Local::now().format("%H:%M"),
                    job.name
                );
                let rec = run_job(&job).await;
                eprintln!(
                    "{} {} {} {DIM}{:.0}s{}{RESET}",
                    Local::now().format("%H:%M"),
                    if rec.ok {
                        format!("{GREEN}✓{RESET}")
                    } else {
                        format!("{RED}✗{RESET}")
                    },
                    job.name,
                    rec.seconds,
                    rec.cost_usd
                        .map(|c| format!(" · ${c:.3}"))
                        .unwrap_or_default()
                );
                notify(&job, &rec, prev.as_ref()).await;
                running.lock().await.remove(&job.name);
            });
        }
        let _ = write_private(&state_path(), &serde_json::to_string_pretty(&state)?);
        tokio::time::sleep(Duration::from_secs(15)).await;
    }
}

// ───────────────────────────── CLI ─────────────────────────────

#[allow(clippy::too_many_arguments)]
pub fn add(
    name: &str,
    prompt: &str,
    every: Option<&str>,
    cron: Option<&str>,
    cwd: Option<PathBuf>,
    model: Option<String>,
    mode: &str,
    allow: Vec<String>,
    notify: Notify,
) -> Result<i32> {
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        || name.is_empty()
    {
        bail!("job names may use letters, digits, - and _");
    }
    let schedule = match (every, cron) {
        (Some(e), None) => format!("every {e}"),
        (None, Some(c)) => c.to_string(),
        _ => bail!("give exactly one of --every or --cron"),
    };
    let sched = parse_schedule(&schedule)?;
    if !["plan", "default", "accept-edits", "bypass"].contains(&mode) {
        bail!("mode must be plan, default, accept-edits or bypass");
    }
    let cwd = std::fs::canonicalize(cwd.unwrap_or(std::env::current_dir()?))?;
    let job = Job {
        name: name.into(),
        cwd,
        prompt: prompt.into(),
        schedule,
        model,
        permission_mode: mode.into(),
        allowed_tools: allow,
        max_turns: default_turns(),
        timeout_secs: default_timeout(),
        notify,
        enabled: true,
    };
    let mut jobs = load_jobs()?;
    jobs.retain(|j| j.name != name);
    jobs.push(job.clone());
    save_jobs(&jobs)?;
    let next = sched
        .next(Local::now(), None)
        .map(|t| t.format("%a %d %b %H:%M").to_string())
        .unwrap_or("never".into());
    eprintln!(
        "added job {BOLD}{name}{RESET} ({}) · next run {next}",
        job.schedule
    );
    if mode == "plan" {
        eprintln!("{DIM}runs read-only (plan mode); use --mode accept-edits plus --allow rules to let it change things{RESET}");
    }
    if !daemon_running() {
        eprintln!("{YELLOW}the daemon isn't running: start it with `venus daemon start`, or `venus daemon install` to run it in the background{RESET}");
    }
    Ok(0)
}

fn daemon_running() -> bool {
    std::fs::read_to_string(dir().join("daemon.pid"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .map(pid_alive)
        .unwrap_or(false)
}

pub fn list() -> Result<i32> {
    let jobs = load_jobs()?;
    if jobs.is_empty() {
        println!("No jobs. Add one: venus daemon add ci-watch --every 30m --prompt \"Check CI on my open PRs and summarise failures\"");
        return Ok(0);
    }
    let state = load_state();
    println!(
        "{BOLD}daemon:{RESET} {}",
        if daemon_running() {
            format!("{GREEN}running{RESET}")
        } else {
            format!("{YELLOW}stopped{RESET}")
        }
    );
    for j in jobs {
        let last = runs(&j.name).pop();
        let next = parse_schedule(&j.schedule)
            .ok()
            .and_then(|s| {
                let l = state
                    .last_run
                    .get(&j.name)
                    .and_then(|x| DateTime::parse_from_rfc3339(x).ok())
                    .map(|d| d.with_timezone(&Local));
                s.next(Local::now(), l)
            })
            .map(|t| t.format("%a %H:%M").to_string())
            .unwrap_or("-".into());
        println!(
            "{BOLD}{}{RESET}{}  {}  {DIM}mode {} · next {next} · last {}{RESET}\n  {DIM}{}{RESET}",
            j.name,
            if j.enabled { "" } else { " (disabled)" },
            j.schedule,
            j.permission_mode,
            last.map(|r| format!(
                "{} {}",
                if r.ok { "✓" } else { "✗" },
                &r.started[..16.min(r.started.len())]
            ))
            .unwrap_or("never".into()),
            j.prompt.chars().take(100).collect::<String>()
        );
    }
    Ok(0)
}

pub fn remove(name: &str) -> Result<i32> {
    let mut jobs = load_jobs()?;
    let n = jobs.len();
    jobs.retain(|j| j.name != name);
    if jobs.len() == n {
        bail!("no job named {name}");
    }
    save_jobs(&jobs)?;
    eprintln!("removed {name}");
    Ok(0)
}

pub async fn run_now(name: &str) -> Result<i32> {
    let job = load_jobs()?
        .into_iter()
        .find(|j| j.name == name)
        .ok_or_else(|| anyhow!("no job named {name}"))?;
    let prev = runs(name).pop();
    let rec = run_job(&job).await;
    notify(&job, &rec, prev.as_ref()).await;
    println!(
        "{}\n{}",
        if rec.ok {
            format!("{GREEN}✓ {name}{RESET}")
        } else {
            format!("{RED}✗ {name}{RESET}")
        },
        rec.result
    );
    Ok(if rec.ok { 0 } else { 1 })
}

pub fn logs(name: Option<&str>, n: usize) -> Result<i32> {
    let names: Vec<String> = match name {
        Some(x) => vec![x.to_string()],
        None => load_jobs()?.into_iter().map(|j| j.name).collect(),
    };
    for name in names {
        for r in runs(&name).iter().rev().take(n) {
            println!(
                "{BOLD}{}{RESET} {} {} {DIM}{:.0}s{}{RESET}\n{}\n",
                r.job,
                if r.ok {
                    format!("{GREEN}✓{RESET}")
                } else {
                    format!("{RED}✗{RESET}")
                },
                r.started,
                r.seconds,
                r.cost_usd
                    .map(|c| format!(" · ${c:.3}"))
                    .unwrap_or_default(),
                r.result.trim()
            );
        }
    }
    Ok(0)
}

pub fn install() -> Result<i32> {
    let exe = std::env::current_exe()?;
    if cfg!(target_os = "macos") {
        let home = dirs_home()?;
        let p = home.join("Library/LaunchAgents/dev.venus.daemon.plist");
        let log = dir().join("daemon.log");
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::create_dir_all(dir())?;
        std::fs::write(
            &p,
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>dev.venus.daemon</string>
  <key>ProgramArguments</key><array><string>{}</string><string>daemon</string><string>start</string></array>
  <key>RunAtLoad</key><true/><key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{log}</string><key>StandardErrorPath</key><string>{log}</string>
</dict></plist>
"#,
                exe.display(),
                log = log.display()
            ),
        )?;
        let _ = std::process::Command::new("launchctl")
            .args(["unload", &p.display().to_string()])
            .status();
        let ok = std::process::Command::new("launchctl")
            .args(["load", &p.display().to_string()])
            .status()?
            .success();
        eprintln!(
            "{} launchd agent {}",
            if ok { "installed" } else { "wrote" },
            p.display()
        );
        return Ok(0);
    }
    let home = dirs_home()?;
    let unit = home.join(".config/systemd/user/venus-daemon.service");
    std::fs::create_dir_all(unit.parent().unwrap())?;
    std::fs::write(&unit, format!("[Unit]\nDescription=Venus Code background jobs\n\n[Service]\nExecStart={} daemon start\nRestart=on-failure\nRestartSec=30\n\n[Install]\nWantedBy=default.target\n", exe.display()))?;
    let sc = |a: &[&str]| {
        std::process::Command::new("systemctl")
            .arg("--user")
            .args(a)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    if sc(&["daemon-reload"]) && sc(&["enable", "--now", "venus-daemon.service"]) {
        eprintln!(
            "installed and started {} (logs: journalctl --user -u venus-daemon)",
            unit.display()
        );
    } else {
        eprintln!(
            "wrote {}, but systemd user services aren't available here (common on WSL).\nRun it in the background instead:  nohup venus daemon start >> ~/.venus/daemon/daemon.log 2>&1 &",
            unit.display()
        );
    }
    Ok(0)
}

fn dirs_home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("HOME is not set"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    #[test]
    fn cron_and_intervals() {
        let s = parse_schedule("0 9 * * 1-5").unwrap();
        // Saturday 2026-12-12 → Monday 09:00
        assert_eq!(
            s.next(at(2026, 12, 12, 10, 0), None),
            Some(at(2026, 12, 14, 9, 0))
        );
        let s = parse_schedule("*/15 * * * *").unwrap();
        assert_eq!(
            s.next(at(2026, 12, 8, 10, 7), None),
            Some(at(2026, 12, 8, 10, 15))
        );
        let s = parse_schedule("30 2 1 * *").unwrap();
        assert_eq!(
            s.next(at(2026, 12, 8, 0, 0), None),
            Some(at(2027, 1, 1, 2, 30))
        );
        let e = parse_schedule("every 30m").unwrap();
        assert_eq!(
            e.next(at(2026, 12, 8, 10, 0), Some(at(2026, 12, 8, 9, 50))),
            Some(at(2026, 12, 8, 10, 20))
        );
        assert!(parse_schedule("every 10s").is_err());
        assert!(parse_schedule("61 * * * *").is_err());
        assert!(parse_schedule("* * *").is_err());
    }
}
