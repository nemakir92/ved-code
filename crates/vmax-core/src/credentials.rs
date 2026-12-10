//! API key storage for `vmax login`.
//!
//! Lookup order for a provider's key: its environment variable (e.g. ANTHROPIC_API_KEY), then
//! the OS keychain (macOS Keychain, Windows Credential Manager, Secret Service on Linux
//! desktops), then `~/.vmax/credentials.json` (mode 0600) where no keychain exists — WSL,
//! servers and containers.
//!
//! Keys never appear in settings files, and the agent cannot read them: the file is a hard
//! read-deny for the Read tool and is hidden (with the rest of ~/.vmax) inside the sandbox.

use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

const SERVICE: &str = "vmax";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    Env,
    Keychain,
    File,
}

impl KeySource {
    pub fn label(&self) -> &'static str {
        match self {
            KeySource::Env => "environment variable",
            KeySource::Keychain => "OS keychain",
            KeySource::File => "~/.vmax/credentials.json",
        }
    }
}

pub fn file_path() -> PathBuf {
    crate::config::vmax_home().join("credentials.json")
}

fn disabled_keychain() -> bool {
    // Tests and CI: never touch the real keychain.
    crate::config::vmax_env("NO_KEYCHAIN").is_some()
}

/// Run a keychain operation on its own thread with a time limit. Desktop keychains can block
/// (an unlock dialog, a missing D-Bus) and some backends need their own async runtime; a hang or
/// panic there must never take the CLI down, so any failure simply falls back to the file.
fn keychain<T: Send + 'static>(
    op: impl FnOnce(keyring::Entry) -> keyring::Result<T> + Send + 'static,
    account: &str,
) -> Option<keyring::Result<T>> {
    if disabled_keychain() {
        return None;
    }
    let account = account.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            let _g = rt.enter();
            let entry = keyring::Entry::new(SERVICE, &account).ok()?;
            Some(op(entry))
        }));
        let _ = tx.send(res.ok().flatten());
    });
    rx.recv_timeout(Duration::from_secs(4)).ok().flatten()
}

fn read_file() -> BTreeMap<String, String> {
    std::fs::read_to_string(file_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_file(m: &BTreeMap<String, String>) -> Result<()> {
    let path = file_path();
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("json.tmp");
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).context("writing credentials file")?;
        f.write_all(serde_json::to_string_pretty(m)?.as_bytes())?;
    }
    std::fs::rename(&tmp, &path)?;
    if m.is_empty() {
        let _ = std::fs::remove_file(&path);
    }
    Ok(())
}

/// The stored key for `provider` (keychain, then file). Environment variables are checked by
/// the caller, which knows the provider's variable name.
pub fn stored(provider: &str) -> Option<(String, KeySource)> {
    if let Some(Ok(k)) = keychain(|e| e.get_password(), provider) {
        if !k.is_empty() {
            return Some((k, KeySource::Keychain));
        }
    }
    read_file()
        .get(provider)
        .filter(|k| !k.is_empty())
        .map(|k| (k.clone(), KeySource::File))
}

/// Full lookup: environment variable first, then the stored key.
pub fn resolve(provider: &str, env_var: Option<&str>) -> Option<(String, KeySource)> {
    if let Some(v) = env_var {
        if let Ok(k) = std::env::var(v) {
            if !k.trim().is_empty() {
                return Some((k.trim().to_string(), KeySource::Env));
            }
        }
    }
    stored(provider)
}

/// Save a key: keychain if available, otherwise the 0600 file. Returns where it went.
/// The key for a configured provider: its environment variable, then the stored credential
/// (the provider's own, or the one named by `credential`).
pub fn resolve_cfg(
    provider: &str,
    cfg: &crate::config::ProviderConfig,
) -> Option<(String, KeySource)> {
    resolve(
        cfg.credential.as_deref().unwrap_or(provider),
        cfg.api_key_env.as_deref(),
    )
}

pub fn save(provider: &str, key: &str) -> Result<KeySource> {
    let key = key.trim().to_string();
    anyhow::ensure!(!key.is_empty(), "empty key");
    let k2 = key.clone();
    if let Some(Ok(())) = keychain(move |e| e.set_password(&k2), provider) {
        // Verify the round trip: some keychains accept writes they can't read back.
        if matches!(stored(provider), Some((ref k, KeySource::Keychain)) if *k == key) {
            // Don't leave an older plaintext copy behind.
            let mut m = read_file();
            if m.remove(provider).is_some() {
                write_file(&m)?;
            }
            return Ok(KeySource::Keychain);
        }
    }
    let mut m = read_file();
    m.insert(provider.to_string(), key);
    write_file(&m)?;
    Ok(KeySource::File)
}

/// Remove the stored key from both the keychain and the file. Returns true if one existed.
pub fn delete(provider: &str) -> Result<bool> {
    let mut removed = matches!(keychain(|e| e.delete_credential(), provider), Some(Ok(())));
    let mut m = read_file();
    if m.remove(provider).is_some() {
        removed = true;
        write_file(&m)?;
    }
    Ok(removed)
}

/// Show only the start and end of a key: "sk-ant-api03…x9Qa".
pub fn mask(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 12 {
        return "•".repeat(chars.len().min(8));
    }
    let head: String = chars[..10].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masking() {
        assert_eq!(
            mask("sk-ant-api03-abcdefghijklmnop-x9Qa"),
            "sk-ant-api…x9Qa"
        );
        assert_eq!(mask("short"), "•••••");
    }
}
