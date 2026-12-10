//! OS-level sandbox for shell commands.
//!
//! * Linux: bubblewrap (`bwrap`) — read-only root filesystem, writable workspace + caches,
//!   credential directories hidden, private /tmp, optional network namespace isolation.
//! * macOS: Seatbelt (`sandbox-exec`) with a generated profile of the same shape.
//! * Elsewhere / unavailable: falls back to unsandboxed execution unless `sandbox.mode = required`.

use anyhow::{bail, Result};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::config::{expand_tilde, vmax_home, SandboxMode, SandboxSettings};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxKind {
    Bubblewrap,
    Seatbelt,
    None,
}

static AVAILABLE: OnceLock<SandboxKind> = OnceLock::new();

fn which(bin: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(bin))
            .find(|p| p.is_file())
    })
}

/// Detect (once) which sandbox actually works on this machine. bwrap can be installed but
/// unusable (e.g. inside containers without user namespaces), so we probe it.
pub fn detect() -> SandboxKind {
    *AVAILABLE.get_or_init(|| {
        if cfg!(target_os = "macos") && Path::new("/usr/bin/sandbox-exec").exists() {
            return SandboxKind::Seatbelt;
        }
        if cfg!(target_os = "linux") {
            if let Some(b) = which("bwrap") {
                let ok = std::process::Command::new(b)
                    .args([
                        "--ro-bind",
                        "/",
                        "/",
                        "--dev",
                        "/dev",
                        "--proc",
                        "/proc",
                        "--unshare-net",
                        "true",
                    ])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if ok {
                    return SandboxKind::Bubblewrap;
                }
            }
        }
        SandboxKind::None
    })
}

const HIDDEN: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".config/gcloud",
    ".azure",
    ".kube",
    ".docker",
    ".config/gh",
    ".netrc",
    ".git-credentials",
    // Home folders of this tool's former names (Ved, Venus Code, Vector Code); they may still
    // hold API keys from before the rename.
    ".ved",
    ".venus",
    ".vector",
];

/// The real paths of everything the sandbox must hide (credential stores and V-max's home).
/// Symlinks are resolved: on WSL, `~/.aws` or `~/.ssh` often link to the Windows profile, and
/// bwrap cannot mount over a symlink. Dangling links have nothing to hide and are skipped.
pub fn hidden_targets(home: Option<&Path>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = vec![];
    let mut add = |p: PathBuf| {
        if let Ok(real) = std::fs::canonicalize(&p) {
            if !out.contains(&real) {
                out.push(real);
            }
        }
    };
    if let Some(h) = home {
        for hid in HIDDEN {
            add(h.join(hid));
        }
    }
    add(vmax_home());
    out
}

/// Build the argv that runs `command` under the sandbox.
pub fn shell_quote(a: &str) -> String {
    if !a.is_empty()
        && a.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:@+,".contains(&b))
    {
        a.to_string()
    } else {
        format!("'{}'", a.replace('\'', "'\\''"))
    }
}

/// Run `true` through the full sandbox once, to surface setup problems with a clear message.
pub fn self_test(cwd: &Path, cfg: &SandboxSettings) -> std::result::Result<SandboxKind, String> {
    let (argv, kind) =
        wrap("true", cwd, &[cwd.to_path_buf()], cfg, false).map_err(|e| e.to_string())?;
    if kind == SandboxKind::None {
        return Ok(kind);
    }
    let o = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .map_err(|e| e.to_string())?;
    if o.status.success() {
        Ok(kind)
    } else {
        Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
    }
}

pub fn wrap(
    command: &str,
    cwd: &Path,
    roots: &[PathBuf],
    cfg: &SandboxSettings,
    force_off: bool,
) -> Result<(Vec<String>, SandboxKind)> {
    let shell = if Path::new("/bin/bash").exists() {
        "/bin/bash"
    } else {
        "/bin/sh"
    };
    let plain = vec![shell.to_string(), "-c".to_string(), command.to_string()];
    if force_off || cfg.mode == SandboxMode::Off {
        return Ok((plain, SandboxKind::None));
    }
    let kind = detect();
    let home = dirs::home_dir();
    let writable: Vec<PathBuf> = roots
        .iter()
        .cloned()
        .chain(cfg.writable_paths.iter().map(|p| expand_tilde(p)))
        .filter(|p| p.exists())
        .collect();
    match kind {
        SandboxKind::Bubblewrap => {
            let mut a: Vec<String> = vec!["bwrap".into()];
            let mut push = |xs: &[&str]| a.extend(xs.iter().map(|s| s.to_string()));
            push(&[
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--tmpfs",
                "/tmp",
            ]);
            push(&[
                "--unshare-pid",
                "--unshare-ipc",
                "--unshare-uts",
                "--die-with-parent",
                "--new-session",
            ]);
            if !cfg.network {
                push(&["--unshare-net"]);
            }
            for w in &writable {
                // Bind the real directory: bwrap can't mount onto a symlink.
                let real = std::fs::canonicalize(w).unwrap_or_else(|_| w.clone());
                let s = real.to_string_lossy().to_string();
                // The symlink itself lives in the read-only root and still points here.
                a.extend(["--bind".into(), s.clone(), s]);
            }
            for p in hidden_targets(home.as_deref()) {
                if p.is_dir() {
                    a.extend(["--tmpfs".into(), p.to_string_lossy().to_string()]);
                } else if p.is_file() {
                    a.extend([
                        "--ro-bind".into(),
                        "/dev/null".into(),
                        p.to_string_lossy().to_string(),
                    ]);
                }
            }
            a.extend([
                "--chdir".into(),
                cwd.to_string_lossy().to_string(),
                "--".into(),
            ]);
            a.extend(plain);
            Ok((a, kind))
        }
        SandboxKind::Seatbelt => {
            let q = |p: &Path| {
                format!(
                    "\"{}\"",
                    p.to_string_lossy()
                        .replace('\\', "\\\\")
                        .replace('"', "\\\"")
                )
            };
            let mut prof = String::from(
                "(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write*\n",
            );
            for w in &writable {
                let real = std::fs::canonicalize(w).unwrap_or(w.clone());
                prof += &format!("  (subpath {})\n", q(&real));
            }
            prof += "  (subpath \"/private/tmp\") (subpath \"/private/var/folders\") (literal \"/dev/null\") (literal \"/dev/tty\") (regex #\"^/dev/fd/\"))\n";
            if let Some(h) = &home {
                prof += "(deny file-read* file-write*\n";
                for hid in HIDDEN {
                    prof += &format!("  (subpath {})\n", q(&h.join(hid)));
                }
                for real in hidden_targets(Some(h)) {
                    prof += &format!("  (subpath {})\n", q(&real));
                }
                prof += &format!("  (subpath {}))\n", q(&vmax_home()));
            }
            if !cfg.network {
                prof += "(deny network*)\n(allow network* (remote unix-socket))\n";
            }
            let mut a = vec!["/usr/bin/sandbox-exec".to_string(), "-p".into(), prof];
            a.extend(plain);
            Ok((a, kind))
        }
        SandboxKind::None => {
            if cfg.mode == SandboxMode::Required {
                bail!("sandbox.mode is 'required' but no working OS sandbox was found (install bubblewrap on Linux)");
            }
            Ok((plain, kind))
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn symlinked_credential_dirs_are_hidden_at_their_target() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("winprofile/.aws");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("credentials"), "secret").unwrap();
        let home = d.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::os::unix::fs::symlink(&real, home.join(".aws")).unwrap();
        std::os::unix::fs::symlink("/nonexistent/x", home.join(".ssh")).unwrap();
        let t = hidden_targets(Some(&home));
        assert!(t.contains(&std::fs::canonicalize(&real).unwrap()));
        assert!(!t.iter().any(|p| p.ends_with(".ssh")));
    }
}
