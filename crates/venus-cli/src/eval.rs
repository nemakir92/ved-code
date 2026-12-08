//! `venus eval`: measure the agent on task suites, so changes to prompts, tools or models are
//! judged by numbers instead of impressions.
//!
//! Each task runs in a fresh directory, through a separate headless `venus` process (bypass mode,
//! OS sandbox still on). Hidden test files are written only after the agent finishes, then the
//! task's check commands decide pass or fail. Results go to results.jsonl and summary.md.
//!
//! `--swebench instances.jsonl` instead produces predictions.jsonl for the official SWE-bench
//! harness, which grades patches in its own containers.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::term::{BOLD, CYAN, DIM, GREEN, RED, RESET, YELLOW};

#[derive(Debug, Clone, Deserialize)]
pub struct Suite {
    pub name: String,
    #[serde(default)]
    pub model: Option<String>,
    pub tasks: Vec<Task>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Task {
    pub id: String,
    pub prompt: String,
    /// Files to create before the agent starts (path → content).
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    /// Or start from a repository: a git URL or a local directory.
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
    /// Commands run before the agent (not sandboxed: installing dependencies may need network).
    #[serde(default)]
    pub setup: Vec<String>,
    /// Files written after the agent finishes and before checks — tests it must not see.
    #[serde(default)]
    pub hidden_files: BTreeMap<String, String>,
    /// All must exit 0 for the task to pass.
    pub check: Vec<String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub max_turns: Option<usize>,
    /// A known-good answer (files to write), used by `--oracle` to validate the suite itself.
    #[serde(default)]
    pub solution: BTreeMap<String, String>,
}

fn default_timeout() -> u64 {
    1200
}

#[derive(Debug, Clone, Serialize)]
pub struct RunResult {
    pub task: String,
    pub attempt: usize,
    pub passed: bool,
    pub seconds: f64,
    pub cost_usd: Option<f64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// The agent itself failed (API error, timeout) rather than the checks.
    pub agent_error: Option<String>,
    pub check_output: String,
    pub files_changed: usize,
}

pub struct Opts {
    pub model: Option<String>,
    pub jobs: usize,
    pub repeat: usize,
    pub out: Option<PathBuf>,
    pub keep: bool,
    pub only: Vec<String>,
    /// Apply each task's `solution` instead of running the agent (checks the suite, not the agent).
    pub oracle: bool,
}

const SMOKE: &str = include_str!("eval_smoke.json");

pub fn load_suite(spec: &str) -> Result<Suite> {
    let text = if spec == "smoke" || spec == "builtin:smoke" {
        SMOKE.to_string()
    } else {
        std::fs::read_to_string(spec).with_context(|| format!("reading suite {spec}"))?
    };
    let s: Suite = serde_json::from_str(&text).with_context(|| format!("parsing suite {spec}"))?;
    if s.tasks.is_empty() {
        bail!("suite {spec} has no tasks");
    }
    Ok(s)
}

/// Check commands run code the agent wrote, so they go through the OS sandbox (workspace-only
/// writes, no network) with a scrubbed environment, like the agent's own shell commands.
async fn sh_sandboxed(cmd: &str, dir: &Path, timeout: Duration) -> (bool, String) {
    let cfg = venus_core::config::SandboxSettings::default();
    let argv =
        match venus_core::security::sandbox::wrap(cmd, dir, &[dir.to_path_buf()], &cfg, false) {
            Ok((a, _)) => a,
            Err(e) => return (false, format!("sandbox: {e}")),
        };
    let child = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(dir)
        .env_clear()
        .envs(venus_core::security::secrets::scrubbed_env(&[]))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    collect(child, cmd, timeout).await
}

async fn sh(cmd: &str, dir: &Path, timeout: Duration) -> (bool, String) {
    let child = tokio::process::Command::new("/bin/sh")
        .args(["-c", cmd])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    collect(child, cmd, timeout).await
}

async fn collect(
    child: std::io::Result<tokio::process::Child>,
    cmd: &str,
    timeout: Duration,
) -> (bool, String) {
    let Ok(child) = child else {
        return (false, format!("could not run: {cmd}"));
    };
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Err(_) => (
            false,
            format!("timed out after {}s: {cmd}", timeout.as_secs()),
        ),
        Ok(Err(e)) => (false, e.to_string()),
        Ok(Ok(o)) => {
            let mut s = String::from_utf8_lossy(&o.stdout).to_string();
            s.push_str(&String::from_utf8_lossy(&o.stderr));
            (o.status.success(), s)
        }
    }
}

fn write_files(dir: &Path, files: &BTreeMap<String, String>) -> Result<()> {
    for (rel, content) in files {
        let rel = Path::new(rel);
        if rel.is_absolute() || rel.components().any(|c| c.as_os_str() == "..") {
            bail!(
                "task file paths must be relative and stay inside the task: {}",
                rel.display()
            );
        }
        let p = dir.join(rel);
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(&p, content)?;
    }
    Ok(())
}

async fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let o = tokio::process::Command::new("git")
        .args(["-c", "user.email=eval@venus", "-c", "user.name=venus-eval"])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .await?;
    if !o.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&o.stdout).to_string())
}

/// Create the task's starting state in `dir` as a git repo with one commit.
async fn prepare(task: &Task, dir: &Path) -> Result<()> {
    match &task.repo {
        Some(r) if Path::new(r).is_dir() => {
            let st = tokio::process::Command::new("cp")
                .args(["-a", &format!("{r}/."), &dir.display().to_string()])
                .status()
                .await?;
            if !st.success() {
                bail!("copying {r} failed");
            }
        }
        Some(url) => {
            git(
                Path::new("."),
                &["clone", "--quiet", url, &dir.display().to_string()],
            )
            .await?;
        }
        None => std::fs::create_dir_all(dir)?,
    }
    if let Some(c) = &task.commit {
        git(dir, &["checkout", "--quiet", c]).await?;
    }
    write_files(dir, &task.files)?;
    if !dir.join(".git").exists() {
        git(dir, &["init", "--quiet"]).await?;
    }
    git(dir, &["add", "-A"]).await?;
    let _ = git(
        dir,
        &[
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "eval: starting state",
        ],
    )
    .await;
    for s in &task.setup {
        let (ok, out) = sh(s, dir, Duration::from_secs(900)).await;
        if !ok {
            bail!("setup command failed: {s}\n{}", tail(&out, 2000));
        }
    }
    Ok(())
}

fn tail(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut i = s.len() - n;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    format!("…{}", &s[i..])
}

/// Run the agent headless in `dir`. Returns its JSON result line.
async fn run_agent(
    prompt: &str,
    dir: &Path,
    model: Option<&str>,
    max_turns: Option<usize>,
    timeout: Duration,
) -> Result<Value> {
    let exe = std::env::current_exe()?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("-p")
        .arg(prompt)
        .args([
            "--output-format",
            "json",
            "--permission-mode",
            "bypass",
            "--no-session-persistence",
        ])
        .current_dir(dir)
        .env("VENUS_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(m) = model {
        cmd.args(["-m", m]);
    }
    if let Some(t) = max_turns {
        cmd.args(["--max-turns", &t.to_string()]);
    }
    let child = cmd.spawn()?;
    let o = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Err(_) => bail!("agent timed out after {}s", timeout.as_secs()),
        Ok(r) => r?,
    };
    let stdout = String::from_utf8_lossy(&o.stdout);
    let line = stdout
        .lines()
        .rev()
        .find(|l| l.starts_with('{'))
        .with_context(|| {
            format!(
                "agent produced no result: {}",
                tail(&String::from_utf8_lossy(&o.stderr), 1500)
            )
        })?;
    Ok(serde_json::from_str(line)?)
}

async fn run_task(
    task: Task,
    attempt: usize,
    model: Option<String>,
    root: PathBuf,
    keep: bool,
    oracle: bool,
) -> RunResult {
    let start = Instant::now();
    let dir = root.join("work").join(format!("{}-{attempt}", task.id));
    let mut r = RunResult {
        task: task.id.clone(),
        attempt,
        passed: false,
        seconds: 0.0,
        cost_usd: None,
        input_tokens: 0,
        output_tokens: 0,
        agent_error: None,
        check_output: String::new(),
        files_changed: 0,
    };
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(e) = prepare(&task, &dir).await {
        r.agent_error = Some(format!("setup: {e:#}"));
        r.seconds = start.elapsed().as_secs_f64();
        return r;
    }
    let outcome = if oracle {
        write_files(&dir, &task.solution).map(
            |_| json!({"is_error": task.solution.is_empty(), "result": "no solution in suite"}),
        )
    } else {
        run_agent(
            &task.prompt,
            &dir,
            model.as_deref(),
            task.max_turns,
            Duration::from_secs(task.timeout_secs),
        )
        .await
    };
    if oracle {
        // Scripts in solutions need their executable bit, as an agent would set it.
        for f in task.solution.keys().filter(|f| f.ends_with(".sh")) {
            let _ = sh(&format!("chmod +x '{f}'"), &dir, Duration::from_secs(5)).await;
        }
    }
    match outcome {
        Ok(v) => {
            if v["is_error"].as_bool().unwrap_or(false) {
                r.agent_error = Some(tail(v["result"].as_str().unwrap_or("error"), 500));
            }
            r.cost_usd = v["total_cost_usd"].as_f64();
            r.input_tokens = v["usage"]["input_tokens"].as_u64().unwrap_or(0);
            r.output_tokens = v["usage"]["output_tokens"].as_u64().unwrap_or(0);
        }
        Err(e) => r.agent_error = Some(format!("{e:#}")),
    }
    if let Ok(s) = git(&dir, &["status", "--porcelain"]).await {
        r.files_changed = s.lines().count();
    }
    // Checks run whatever the agent reported: partial work can still pass.
    if let Err(e) = write_files(&dir, &task.hidden_files) {
        r.check_output = format!("writing hidden files: {e}");
    } else {
        let mut all_ok = true;
        let mut out = String::new();
        for c in &task.check {
            let (ok, o) = sh_sandboxed(c, &dir, Duration::from_secs(600)).await;
            out.push_str(&format!("$ {c}\n{}\n", tail(&o, 3000)));
            if !ok {
                all_ok = false;
                break;
            }
        }
        r.passed = all_ok && !task.check.is_empty();
        r.check_output = out;
    }
    r.seconds = start.elapsed().as_secs_f64();
    if !keep && r.passed {
        let _ = std::fs::remove_dir_all(&dir);
    }
    r
}

fn out_dir(opts: &Opts, label: &str) -> PathBuf {
    opts.out.clone().unwrap_or_else(|| {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        PathBuf::from(format!("venus-eval-{label}-{t}"))
    })
}

pub async fn run(spec: &str, opts: Opts) -> Result<i32> {
    let suite = load_suite(spec)?;
    let model = opts.model.clone().or(suite.model.clone());
    let root = out_dir(&opts, &suite.name);
    std::fs::create_dir_all(root.join("work"))?;
    let root = std::fs::canonicalize(&root)?;
    let tasks: Vec<Task> = suite
        .tasks
        .iter()
        .filter(|t| opts.only.is_empty() || opts.only.iter().any(|o| t.id.contains(o.as_str())))
        .cloned()
        .collect();
    if tasks.is_empty() {
        bail!("no tasks match {:?}", opts.only);
    }
    let total = tasks.len() * opts.repeat.max(1);
    eprintln!(
        "{BOLD}venus eval{RESET} {} · {} task{} × {} · model {} · {} parallel\n{DIM}output: {}{RESET}",
        suite.name,
        tasks.len(),
        if tasks.len() == 1 { "" } else { "s" },
        opts.repeat.max(1),
        model.as_deref().unwrap_or("(settings default)"),
        opts.jobs.max(1),
        root.display()
    );
    let sem = Arc::new(tokio::sync::Semaphore::new(opts.jobs.max(1)));
    let mut handles = vec![];
    for attempt in 1..=opts.repeat.max(1) {
        for t in &tasks {
            let (t, model, root, sem) = (t.clone(), model.clone(), root.clone(), sem.clone());
            let (keep, oracle) = (opts.keep, opts.oracle);
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire_owned().await;
                run_task(t, attempt, model, root, keep, oracle).await
            }));
        }
    }
    let mut results = vec![];
    let mut done = 0;
    for h in handles {
        let r = h.await?;
        done += 1;
        let mark = if r.passed {
            format!("{GREEN}✓ pass{RESET}")
        } else {
            format!("{RED}✗ fail{RESET}")
        };
        eprintln!(
            "[{done}/{total}] {mark} {}{} {DIM}{:.0}s{}{}{RESET}",
            r.task,
            if opts.repeat > 1 {
                format!(" #{}", r.attempt)
            } else {
                String::new()
            },
            r.seconds,
            r.cost_usd
                .map(|c| format!(" · ${c:.3}"))
                .unwrap_or_default(),
            r.agent_error
                .as_ref()
                .map(|e| format!(" · {}", e.lines().next().unwrap_or("")))
                .unwrap_or_default()
        );
        results.push(r);
    }
    let jsonl: String = results
        .iter()
        .map(|r| serde_json::to_string(r).unwrap_or_default() + "\n")
        .collect();
    std::fs::write(root.join("results.jsonl"), jsonl)?;
    let summary = summarize(&suite.name, model.as_deref(), &results);
    std::fs::write(root.join("summary.md"), &summary)?;
    let passed = results.iter().filter(|r| r.passed).count();
    let cost: f64 = results.iter().filter_map(|r| r.cost_usd).sum::<f64>() + 0.0;
    eprintln!(
        "\n{BOLD}{passed}/{} passed ({:.0}%){RESET} · ${cost:.3} · {DIM}{}{RESET}",
        results.len(),
        100.0 * passed as f64 / results.len().max(1) as f64,
        root.join("summary.md").display()
    );
    if results.iter().any(|r| !r.passed) && !opts.keep {
        eprintln!(
            "{DIM}failed runs are kept in {} for inspection{RESET}",
            root.join("work").display()
        );
    }
    Ok(if passed == results.len() { 0 } else { 1 })
}

pub fn summarize(name: &str, model: Option<&str>, results: &[RunResult]) -> String {
    let passed = results.iter().filter(|r| r.passed).count();
    let cost: f64 = results.iter().filter_map(|r| r.cost_usd).sum::<f64>() + 0.0;
    let secs: f64 = results.iter().map(|r| r.seconds).sum();
    let mut s = format!(
        "# venus eval: {name}\n\nModel: `{}` · Venus Code {}\n\n**{passed}/{} passed ({:.1}%)** · cost ${cost:.3} · {:.0}s of agent time\n\n| task | passed | avg time | avg cost | tokens in/out |\n|---|---|---|---|---|\n",
        model.unwrap_or("default"),
        env!("CARGO_PKG_VERSION"),
        results.len(),
        100.0 * passed as f64 / results.len().max(1) as f64,
        secs
    );
    let mut by: BTreeMap<&str, Vec<&RunResult>> = BTreeMap::new();
    for r in results {
        by.entry(&r.task).or_default().push(r);
    }
    for (task, rs) in by {
        let n = rs.len() as f64;
        let p = rs.iter().filter(|r| r.passed).count();
        let c: Vec<f64> = rs.iter().filter_map(|r| r.cost_usd).collect();
        s.push_str(&format!(
            "| {task} | {p}/{} | {:.0}s | {} | {}/{} |\n",
            rs.len(),
            rs.iter().map(|r| r.seconds).sum::<f64>() / n,
            if c.is_empty() {
                "–".into()
            } else {
                format!("${:.3}", c.iter().sum::<f64>() / c.len() as f64)
            },
            rs.iter().map(|r| r.input_tokens).sum::<u64>() / rs.len() as u64,
            rs.iter().map(|r| r.output_tokens).sum::<u64>() / rs.len() as u64,
        ));
    }
    s
}

// ───────────────────────────── SWE-bench ─────────────────────────────

const SWE_GUIDE: &str = "\n\n---\nYou are working in a checkout of the repository at the commit where this issue was reported. \
Resolve the issue with a minimal, focused change to the source code. Reproduce the problem first if you can. \
Do not modify or add test files (hidden tests will be used to grade the fix). Do not ask questions; finish when the fix is complete.";

/// Generate SWE-bench predictions (instance_id, model_name_or_path, model_patch) for the
/// official harness. Instances are the dataset's JSONL rows (repo, base_commit, problem_statement).
pub async fn swebench(instances: &Path, limit: Option<usize>, opts: Opts) -> Result<i32> {
    let text = std::fs::read_to_string(instances)?;
    let mut rows: Vec<Value> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()
        .context("instances must be JSONL (one SWE-bench instance per line)")?;
    if !opts.only.is_empty() {
        rows.retain(|r| {
            opts.only
                .iter()
                .any(|o| r["instance_id"].as_str().unwrap_or("").contains(o.as_str()))
        });
    }
    if let Some(n) = limit {
        rows.truncate(n);
    }
    let root = out_dir(&opts, "swebench");
    std::fs::create_dir_all(root.join("work"))?;
    let root = std::fs::canonicalize(&root)?;
    let label = format!(
        "venus-code-{}/{}",
        env!("CARGO_PKG_VERSION"),
        opts.model.as_deref().unwrap_or("default")
    );
    eprintln!(
        "{BOLD}venus eval --swebench{RESET} {} instances · {} parallel\n{DIM}output: {}{RESET}",
        rows.len(),
        opts.jobs.max(1),
        root.display()
    );
    let sem = Arc::new(tokio::sync::Semaphore::new(opts.jobs.max(1)));
    let mut handles = vec![];
    for row in rows {
        let (sem, root, model, label) =
            (sem.clone(), root.clone(), opts.model.clone(), label.clone());
        handles.push(tokio::spawn(async move {
            let _p = sem.acquire_owned().await;
            let id = row["instance_id"].as_str().unwrap_or("unknown").to_string();
            let dir = root.join("work").join(id.replace('/', "__"));
            let task = Task {
                id: id.clone(),
                prompt: format!(
                    "{}{SWE_GUIDE}",
                    row["problem_statement"].as_str().unwrap_or("")
                ),
                files: BTreeMap::new(),
                repo: Some(format!(
                    "https://github.com/{}.git",
                    row["repo"].as_str().unwrap_or("")
                )),
                commit: row["base_commit"].as_str().map(String::from),
                setup: vec![],
                hidden_files: BTreeMap::new(),
                check: vec![],
                timeout_secs: 1800,
                max_turns: Some(100),
                solution: BTreeMap::new(),
            };
            let start = Instant::now();
            let _ = std::fs::remove_dir_all(&dir);
            let mut err = None;
            let mut cost = None;
            if let Err(e) = prepare(&task, &dir).await {
                err = Some(format!("{e:#}"));
            } else {
                match run_agent(
                    &task.prompt,
                    &dir,
                    model.as_deref(),
                    task.max_turns,
                    Duration::from_secs(task.timeout_secs),
                )
                .await
                {
                    Ok(v) => cost = v["total_cost_usd"].as_f64(),
                    Err(e) => err = Some(format!("{e:#}")),
                }
            }
            let patch = git(&dir, &["diff", "HEAD"]).await.unwrap_or_default();
            (
                json!({"instance_id": id, "model_name_or_path": label, "model_patch": patch}),
                err,
                cost,
                start.elapsed().as_secs_f64(),
            )
        }));
    }
    let mut preds = String::new();
    let mut with_patch = 0;
    for h in handles {
        let (p, err, cost, secs) = h.await?;
        let has = !p["model_patch"].as_str().unwrap_or("").trim().is_empty();
        with_patch += has as usize;
        eprintln!(
            "{} {} {DIM}{secs:.0}s{}{}{RESET}",
            if has {
                format!("{GREEN}patch{RESET}")
            } else {
                format!("{YELLOW}empty{RESET}")
            },
            p["instance_id"].as_str().unwrap_or(""),
            cost.map(|c| format!(" · ${c:.3}")).unwrap_or_default(),
            err.map(|e| format!(" · {}", e.lines().next().unwrap_or("")))
                .unwrap_or_default()
        );
        preds.push_str(&(p.to_string() + "\n"));
    }
    let out = root.join("predictions.jsonl");
    std::fs::write(&out, preds)?;
    eprintln!(
        "\n{with_patch} patches written to {}\nGrade them with the official harness:\n  {CYAN}python -m swebench.harness.run_evaluation --dataset_name princeton-nlp/SWE-bench_Lite --predictions_path {} --max_workers 4 --run_id venus{RESET}",
        out.display(),
        out.display()
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_suite_parses_and_paths_are_safe() {
        let s = load_suite("smoke").unwrap();
        assert!(s.tasks.len() >= 5);
        assert!(s
            .tasks
            .iter()
            .all(|t| !t.check.is_empty() && !t.solution.is_empty()));
        let d = tempfile::tempdir().unwrap();
        let mut bad = BTreeMap::new();
        bad.insert("../escape".to_string(), "x".to_string());
        assert!(write_files(d.path(), &bad).is_err());
    }
}
