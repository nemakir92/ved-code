//! Secret redaction (tool output → model) and environment scrubbing (harness → subprocesses).

use regex::Regex;
use std::sync::LazyLock;

static PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----", "private_key"),
        (r"\bsk-ant-[A-Za-z0-9_\-]{20,}", "anthropic_key"),
        (r"\bsk-(proj-)?[A-Za-z0-9_\-]{32,}", "openai_key"),
        (r"\b(AKIA|ASIA)[0-9A-Z]{16}\b", "aws_access_key"),
        (r"\bgh[pousr]_[A-Za-z0-9]{36,}\b", "github_token"),
        (r"\bgithub_pat_[A-Za-z0-9_]{60,}\b", "github_token"),
        (r"\bglpat-[A-Za-z0-9_\-]{20,}\b", "gitlab_token"),
        (r"\bxox[abposr]-[A-Za-z0-9\-]{10,}\b", "slack_token"),
        (r"\bAIza[0-9A-Za-z_\-]{35}\b", "google_api_key"),
        (r"\b(sk|rk)_live_[0-9a-zA-Z]{24,}\b", "stripe_key"),
        (r"\beyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\b", "jwt"),
        (r#"(?i)\b([a-z0-9_]*(?:secret_access_key|api[_-]?key|secret[_-]?key|access[_-]?token|auth[_-]?token|client[_-]?secret|password|passwd))\b(\s*[:=]\s*)["']?([^\s"',;()\[][^\s"',;()]{7,})"#, "assignment"),
        (r"(?i)\b(postgres|postgresql|mysql|mongodb(\+srv)?|redis|amqp)://[^:\s/]+:[^@\s]+@", "connection_string"),
    ]
    .into_iter()
    .map(|(r, k)| (Regex::new(r).unwrap(), k))
    .collect()
});

/// Replace secrets with `[REDACTED:<kind>]`. Returns the redacted text and the number of hits.
pub fn redact(text: &str) -> (String, usize) {
    let mut out = text.to_string();
    let mut hits = 0;
    for (re, kind) in PATTERNS.iter() {
        let n = re.find_iter(&out).count();
        if n == 0 {
            continue;
        }
        hits += n;
        out = if *kind == "assignment" {
            re.replace_all(&out, |c: &regex::Captures| {
                format!("{}{}[REDACTED:secret]", &c[1], &c[2])
            })
            .into_owned()
        } else {
            re.replace_all(&out, format!("[REDACTED:{kind}]").as_str())
                .into_owned()
        };
    }
    (out, hits)
}

static SECRET_ENV: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(KEY|TOKEN|SECRET|PASSWORD|PASSWD|CREDENTIAL|PRIVATE|SESSION|COOKIE|AUTH)")
        .unwrap()
});

const HARNESS_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "VLLM_API_KEY",
];

/// The environment given to shell commands and hooks: the harness env minus anything
/// secret-looking, unless the user explicitly passes it through.
pub fn scrubbed_env(passthrough: &[String]) -> Vec<(String, String)> {
    let vars: Vec<(String, String)> = std::env::vars().collect();
    // GIT_CONFIG_COUNT / GIT_CONFIG_KEY_n / GIT_CONFIG_VALUE_n must be kept or dropped as a set,
    // otherwise git refuses to start. Drop the set only if it carries credentials.
    let git_cfg = |k: &str| {
        k == "GIT_CONFIG_COUNT"
            || k.starts_with("GIT_CONFIG_KEY_")
            || k.starts_with("GIT_CONFIG_VALUE_")
    };
    let git_cfg_secret = vars.iter().filter(|(k, _)| git_cfg(k)).any(|(k, v)| {
        let lk = v.to_lowercase();
        (k.starts_with("GIT_CONFIG_KEY_")
            && (lk.contains("extraheader") || lk.contains("credential") || lk.contains("token")))
            || (k.starts_with("GIT_CONFIG_VALUE_") && redact(v).1 > 0)
    });
    vars.into_iter()
        .filter(|(k, _)| {
            // Never leak the harness's own model credentials, even if passthrough lists them.
            if HARNESS_KEYS.contains(&k.as_str()) {
                return false;
            }
            if passthrough.iter().any(|p| p == k) {
                return true;
            }
            if git_cfg(k) {
                return !git_cfg_secret;
            }
            !SECRET_ENV.is_match(k)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts() {
        let (r, n) =
            redact("key=sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAA and AKIAABCDEFGHIJKLMNOP");
        assert_eq!(n, 2, "{r}");
        assert!(!r.contains("AKIAABCD"));
        let (r, _) = redact("DATABASE_PASSWORD=hunter2hunter2");
        assert!(
            r.contains("[REDACTED:secret]") && !r.contains("hunter2"),
            "{r}"
        );
        let (r, _) = redact("postgres://user:pa55word@db:5432/x");
        assert!(!r.contains("pa55word"));
        let (r, n) = redact("fn main() { println!(\"hello\"); }");
        assert_eq!(n, 0);
        assert!(r.contains("hello"));
    }
}
