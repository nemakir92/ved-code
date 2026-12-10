//! Secrets for V-max Server: the master key that encrypts provider keys at rest, random tokens,
//! token hashing and password hashing.
//!
//! * Provider keys are encrypted with AES-256-GCM under a 32-byte master key kept in
//!   `<data>/master.key` (mode 0600) or given in `VMAX_SERVER_MASTER_KEY` (base64). The provider
//!   name and owner are bound in as associated data, so a ciphertext can't be moved to another
//!   account or provider.
//! * Browser-session and invite tokens are 256-bit random values; only their SHA-256 is stored.
//! * Passwords are hashed with Argon2id.

use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use anyhow::{anyhow, bail, Context, Result};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use base64::Engine;
use sha2::{Digest, Sha256};
use std::path::Path;

pub struct Vault {
    cipher: Aes256Gcm,
}

impl Vault {
    /// Load the master key, creating it on first use.
    pub fn open(data: &Path) -> Result<Vault> {
        let raw = if let Ok(b64) = std::env::var("VMAX_SERVER_MASTER_KEY") {
            base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .context("VMAX_SERVER_MASTER_KEY is not valid base64")?
        } else {
            let p = data.join("master.key");
            if p.exists() {
                check_private(&p)?;
                std::fs::read(&p)?
            } else {
                let k = Aes256Gcm::generate_key(OsRng);
                write_private(&p, k.as_slice())?;
                k.to_vec()
            }
        };
        if raw.len() != 32 {
            bail!("the master key must be 32 bytes");
        }
        Ok(Vault {
            cipher: Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&raw)),
        })
    }

    pub fn seal(&self, owner: i64, provider: &str, secret: &str) -> Result<(Vec<u8>, Vec<u8>)> {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let aad = format!("vmax-key:{owner}:{provider}");
        let ct = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: secret.as_bytes(),
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| anyhow!("encryption failed"))?;
        Ok((nonce.to_vec(), ct))
    }

    pub fn open_secret(
        &self,
        owner: i64,
        provider: &str,
        nonce: &[u8],
        ct: &[u8],
    ) -> Result<String> {
        if nonce.len() != 12 {
            bail!("bad nonce");
        }
        let aad = format!("vmax-key:{owner}:{provider}");
        let pt = self
            .cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ct,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| anyhow!("a stored key could not be decrypted (wrong master key?)"))?;
        Ok(String::from_utf8(pt)?)
    }
}

/// Last four characters, for showing which key is stored.
pub fn hint(key: &str) -> String {
    let tail: String = key
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{tail}")
}

/// 256 random bits, URL-safe.
pub fn token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

pub fn token_hash(t: &str) -> String {
    format!("{:x}", Sha256::digest(t.as_bytes()))
}

pub fn hash_password(pw: &str) -> Result<String> {
    check_password(pw)?;
    let salt = SaltString::generate(&mut OsRng);
    Ok(Argon2::default()
        .hash_password(pw.as_bytes(), &salt)
        .map_err(|e| anyhow!("{e}"))?
        .to_string())
}

pub fn verify_password(pw: &str, hash: &str) -> bool {
    PasswordHash::new(hash)
        .map(|h| Argon2::default().verify_password(pw.as_bytes(), &h).is_ok())
        .unwrap_or(false)
}

/// A hash that never matches, so unknown usernames take as long as wrong passwords.
pub fn dummy_hash() -> &'static str {
    static H: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    H.get_or_init(|| hash_password("not-a-real-password-0").unwrap_or_default())
}

pub fn check_password(pw: &str) -> Result<()> {
    if pw.chars().count() < 10 {
        bail!("passwords need at least 10 characters");
    }
    if pw.len() > 1024 {
        bail!("that password is too long");
    }
    Ok(())
}

pub fn write_private(path: &Path, content: &[u8]) -> Result<()> {
    use std::io::Write;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("tmp");
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(&tmp)?;
    f.write_all(content)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Refuse a master key other users can read.
fn check_private(p: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(p)?.permissions().mode();
        if mode & 0o077 != 0 {
            bail!(
                "{} is readable by other users (mode {:o}); run: chmod 600 {}",
                p.display(),
                mode & 0o777,
                p.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip_and_are_bound_to_owner() {
        let d = tempfile::tempdir().unwrap();
        let v = Vault::open(d.path()).unwrap();
        let (n, c) = v.seal(7, "anthropic", "sk-secret-1234").unwrap();
        assert_eq!(
            v.open_secret(7, "anthropic", &n, &c).unwrap(),
            "sk-secret-1234"
        );
        assert!(v.open_secret(8, "anthropic", &n, &c).is_err());
        assert!(v.open_secret(7, "openai", &n, &c).is_err());
        // Same key file on reopen.
        let v2 = Vault::open(d.path()).unwrap();
        assert!(v2.open_secret(7, "anthropic", &n, &c).is_ok());
        assert_eq!(hint("sk-secret-1234"), "…1234");
    }

    #[test]
    fn passwords() {
        assert!(hash_password("short").is_err());
        let h = hash_password("correct horse battery").unwrap();
        assert!(verify_password("correct horse battery", &h));
        assert!(!verify_password("wrong horse battery", &h));
        assert!(!verify_password("x", "not a hash"));
    }
}
