//! Git worktree isolation for conflict-free parallel agents and sessions.

use anyhow::{bail, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
    pub repo: PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let o = Command::new("git").arg("-C").arg(dir).args(args).output()?;
    if !o.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

pub fn is_git_repo(dir: &Path) -> bool {
    git(dir, &["rev-parse", "--is-inside-work-tree"])
        .map(|s| s == "true")
        .unwrap_or(false)
}

pub fn create(repo: &Path, name: &str) -> Result<Worktree> {
    if !is_git_repo(repo) {
        bail!("worktree isolation needs a git repository");
    }
    let top = PathBuf::from(git(repo, &["rev-parse", "--show-toplevel"])?);
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let id = format!(
        "{}-{}",
        safe.trim_matches('-'),
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    );
    let path = top.join(".vector").join("worktrees").join(&id);
    let branch = format!("vector/{id}");
    std::fs::create_dir_all(path.parent().unwrap())?;
    // Keep worktrees out of `git status` of the main checkout.
    let ignore = top.join(".vector").join("worktrees").join(".gitignore");
    if !ignore.exists() {
        let _ = std::fs::write(&ignore, "*\n");
    }
    git(
        &top,
        &[
            "worktree",
            "add",
            "-b",
            &branch,
            &path.to_string_lossy(),
            "HEAD",
        ],
    )?;
    Ok(Worktree {
        path,
        branch,
        repo: top,
    })
}

impl Worktree {
    /// Remove the worktree if it has no changes; otherwise commit nothing, keep it, and report.
    pub fn finish(&self) -> String {
        let status = git(&self.path, &["status", "--porcelain"]).unwrap_or_default();
        let committed_changes = git(
            &self.repo,
            &["log", "--oneline", &format!("HEAD..{}", self.branch)],
        )
        .unwrap_or_default();
        if status.is_empty() && committed_changes.is_empty() {
            let _ = git(
                &self.repo,
                &[
                    "worktree",
                    "remove",
                    "--force",
                    &self.path.to_string_lossy(),
                ],
            );
            let _ = git(&self.repo, &["branch", "-D", &self.branch]);
            return "worktree had no changes and was removed".into();
        }
        format!(
            "changes kept in worktree {} on branch `{}`.\nUncommitted:\n{}\nCommits:\n{}\nMerge with: git merge {}  (or open a PR from the branch)",
            self.path.display(),
            self.branch,
            if status.is_empty() { "(none)" } else { &status },
            if committed_changes.is_empty() { "(none)" } else { &committed_changes },
            self.branch
        )
    }
}
