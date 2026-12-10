//! Path policy: workspace confinement, symlink-escape protection, protected locations.

use globset::{Glob, GlobSet, GlobSetBuilder};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use crate::config::vmax_home;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathVerdict {
    Ok,
    Ask(String),
    Deny(String),
}

/// Lexically normalise, then canonicalise the deepest existing ancestor so that a symlink
/// inside the workspace pointing outside it is resolved to its real target.
pub fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let raw = crate::config::expand_tilde(p);
    let abs = if raw.is_absolute() {
        raw
    } else {
        cwd.join(raw)
    };
    let mut norm = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::ParentDir => {
                norm.pop();
            }
            Component::CurDir => {}
            other => norm.push(other.as_os_str()),
        }
    }
    let mut existing = norm.clone();
    let mut tail = vec![];
    while !existing.exists() {
        match (
            existing.file_name().map(|s| s.to_os_string()),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                existing = parent.to_path_buf();
            }
            _ => return norm,
        }
    }
    let mut out = std::fs::canonicalize(&existing).unwrap_or(existing);
    for t in tail.into_iter().rev() {
        out.push(t);
    }
    out
}

static SENSITIVE_NAMES: LazyLock<GlobSet> = LazyLock::new(|| {
    let mut b = GlobSetBuilder::new();
    for g in [
        "**/.env",
        "**/.env.*",
        "**/*.pem",
        "**/*.key",
        "**/*.p12",
        "**/*.pfx",
        "**/id_rsa*",
        "**/id_ed25519*",
        "**/id_ecdsa*",
        "**/.netrc",
        "**/.npmrc",
        "**/.pypirc",
        "**/credentials",
        "**/credentials.json",
        "**/*.keystore",
        "**/secrets.*",
        "**/.git-credentials",
    ] {
        b.add(Glob::new(g).unwrap());
    }
    b.build().unwrap()
});

pub struct PathPolicy {
    pub roots: Vec<PathBuf>,
    home: Option<PathBuf>,
}

impl PathPolicy {
    pub fn new(roots: Vec<PathBuf>) -> Self {
        let roots = roots
            .into_iter()
            .map(|r| std::fs::canonicalize(&r).unwrap_or(r))
            .collect();
        Self {
            roots,
            home: dirs::home_dir().map(|h| std::fs::canonicalize(&h).unwrap_or(h)),
        }
    }

    pub fn in_roots(&self, p: &Path) -> bool {
        self.roots.iter().any(|r| p.starts_with(r))
    }

    fn home_join(&self, rel: &str) -> Option<PathBuf> {
        self.home.as_ref().map(|h| h.join(rel))
    }

    fn under_any(&self, p: &Path, rels: &[&str]) -> bool {
        rels.iter()
            .filter_map(|r| self.home_join(r))
            .any(|d| p.starts_with(d))
    }

    pub fn check_read(&self, p: &Path) -> PathVerdict {
        let creds = crate::credentials::file_path();
        let creds = std::fs::canonicalize(&creds).unwrap_or(creds);
        if p == creds {
            return PathVerdict::Deny(
                "V-max's stored API keys are never readable by the agent".into(),
            );
        }
        if self.under_any(
            p,
            &[
                ".ssh",
                ".gnupg",
                ".aws",
                ".config/gcloud",
                ".azure",
                ".kube",
                ".docker/config.json",
                ".config/gh",
                // Home folders of this tool's former names; they may still hold old API keys.
                ".ved",
                ".venus",
                ".vector",
            ],
        ) {
            return PathVerdict::Deny(format!(
                "reading credential store {} is not allowed",
                p.display()
            ));
        }
        let name = p
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if SENSITIVE_NAMES.is_match(p)
            && !name.ends_with(".example")
            && !name.ends_with(".sample")
            && !name.ends_with(".template")
        {
            return PathVerdict::Ask(format!("{} may contain secrets", p.display()));
        }
        if !self.in_roots(p) {
            return PathVerdict::Ask(format!("{} is outside the workspace", p.display()));
        }
        PathVerdict::Ok
    }

    pub fn check_write(&self, p: &Path) -> PathVerdict {
        let vh = std::fs::canonicalize(vmax_home()).unwrap_or_else(|_| vmax_home());
        if p.starts_with(&vh) {
            return PathVerdict::Deny(
                "the agent may not modify V-max's own configuration, trust store or sessions"
                    .into(),
            );
        }
        if p.components().any(|c| c.as_os_str() == ".git") {
            return PathVerdict::Deny(
                "direct writes inside .git are not allowed (use git commands)".into(),
            );
        }
        if let Some(parent) = p.parent() {
            if parent.file_name() == Some(std::ffi::OsStr::new(".vmax")) {
                let n = p.file_name().unwrap_or_default().to_string_lossy();
                if n.starts_with("settings") {
                    return PathVerdict::Deny("the agent may not edit permission settings".into());
                }
            }
        }
        if self.under_any(
            p,
            &[
                ".ssh",
                ".gnupg",
                ".aws",
                ".config/gcloud",
                ".azure",
                ".kube",
                ".docker",
                ".config/gh",
                ".ved",
                ".venus",
                ".vector",
            ],
        ) || self.under_any(
            p,
            &[
                ".bashrc",
                ".bash_profile",
                ".zshrc",
                ".zprofile",
                ".profile",
                ".config/fish",
                ".gitconfig",
                ".config/git",
            ],
        ) {
            return PathVerdict::Deny(format!(
                "writing {} is not allowed (credentials / shell startup files)",
                p.display()
            ));
        }
        if !self.in_roots(p) {
            return PathVerdict::Ask(format!("{} is outside the workspace", p.display()));
        }
        if SENSITIVE_NAMES.is_match(p) {
            return PathVerdict::Ask(format!("{} may contain secrets", p.display()));
        }
        PathVerdict::Ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confinement_and_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let pol = PathPolicy::new(vec![root.clone()]);
        let inside = resolve(&root, "src/main.rs");
        assert_eq!(pol.check_write(&inside), PathVerdict::Ok);
        let escaped = resolve(&root, "../../etc/passwd");
        assert!(matches!(pol.check_write(&escaped), PathVerdict::Ask(_)));
        assert!(matches!(
            pol.check_write(&resolve(&root, ".git/hooks/pre-commit")),
            PathVerdict::Deny(_)
        ));
        assert!(matches!(
            pol.check_read(&resolve(&root, ".env")),
            PathVerdict::Ask(_)
        ));
        assert_eq!(
            pol.check_read(&resolve(&root, ".env.example")),
            PathVerdict::Ok
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("link")).unwrap();
        let pol = PathPolicy::new(vec![root.clone()]);
        let p = resolve(&root, "link/evil.txt");
        assert!(
            matches!(pol.check_write(&p), PathVerdict::Ask(_)),
            "symlink escape must not be treated as inside"
        );
    }
}
