//! OS-level sandbox for shell commands.
//!
//! * Linux: bubblewrap (`bwrap`) — read-only root filesystem, writable workspace + caches,
//!   credential directories hidden, private /tmp, optional network namespace isolation.
//! * macOS: Seatbelt (`sandbox-exec`) with a generated profile of the same shape.
//! * Elsewhere / unavailable: falls back to unsandboxed execution unless `sandbox.mode = required`.

use anyhow::{bail, Result};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::config::{expand_tilde, venus_home, SandboxMode, SandboxSettings};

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
];

/// Build the argv that runs `command` under the sandbox.
/// Quote one argument for `sh -c`.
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
                let s = w.to_string_lossy().to_string();
                a.extend(["--bind".into(), s.clone(), s]);
            }
            if let Some(h) = &home {
                for hid in HIDDEN {
                    let p = h.join(hid);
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
            }
            let vh = venus_home();
            if vh.is_dir() {
                a.extend(["--tmpfs".into(), vh.to_string_lossy().to_string()]);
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
                prof += &format!("  (subpath {}))\n", q(&venus_home()));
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
