//! `venus update` (self-update from GitHub Releases) and the once-a-day "new version" notice.
//!
//! Downloads use the same rules as install.sh: the release asset for this platform plus its
//! `.sha256` file, verified before anything is replaced; the binary is swapped atomically.
//! `VENUS_REPO` picks another repository and `VENUS_DOWNLOAD_BASE` a mirror (or file:// dir).

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use venus_core::config::{env_compat, venus_home};

const DEFAULT_REPO: &str = "nemakir92/venus-code";
const CHECK_EVERY_SECS: u64 = 24 * 3600;

fn repo() -> String {
    env_compat("REPO").unwrap_or_else(|| DEFAULT_REPO.to_string())
}

pub fn current() -> semver::Version {
    semver::Version::parse(env!("CARGO_PKG_VERSION")).expect("valid crate version")
}

fn parse_tag(tag: &str) -> Option<semver::Version> {
    semver::Version::parse(tag.trim().trim_start_matches('v')).ok()
}

/// Asset targets to try, best first. Linux release builds are static musl binaries, which also
/// replace a locally built glibc binary.
fn targets() -> Vec<String> {
    let t = env!("VENUS_BUILD_TARGET").to_string();
    let mut v = vec![t.clone()];
    if t.ends_with("-linux-gnu") {
        v.push(t.replace("-linux-gnu", "-linux-musl"));
    }
    v
}

fn client(timeout: Duration) -> Result<reqwest::Client> {
    Ok(venus_core::net::client_builder()?
        .timeout(timeout)
        .build()?)
}

async fn fetch_bytes(c: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    if let Some(path) = url.strip_prefix("file://") {
        return std::fs::read(path).with_context(|| format!("reading {path}"));
    }
    let r = c.get(url).send().await.map_err(|e| {
        let chain = venus_core::net::error_chain(&e);
        anyhow!("{chain}")
    })?;
    if !r.status().is_success() {
        bail!("HTTP {} for {url}", r.status());
    }
    Ok(r.bytes().await?.to_vec())
}

/// The newest published version, e.g. 0.4.1.
pub async fn latest(timeout: Duration) -> Result<semver::Version> {
    let c = client(timeout)?;
    if let Some(base) = env_compat("DOWNLOAD_BASE") {
        // Mirrors publish the newest tag in latest.txt next to the version folders.
        let b = fetch_bytes(&c, &format!("{}/latest.txt", base.trim_end_matches('/'))).await?;
        return parse_tag(&String::from_utf8_lossy(&b))
            .ok_or_else(|| anyhow!("latest.txt on the mirror does not hold a version"));
    }
    // github.com/<repo>/releases/latest redirects to …/releases/tag/vX.Y.Z — no API rate limit.
    let url = format!("https://github.com/{}/releases/latest", repo());
    let r = c
        .get(&url)
        .send()
        .await
        .map_err(|e| anyhow!("{}", venus_core::net::error_chain(&e)))?;
    let final_url = r.url().to_string();
    let tag = final_url
        .rsplit_once("/tag/")
        .map(|(_, t)| t.to_string())
        .ok_or_else(|| anyhow!("no published release found at {url}"))?;
    parse_tag(&tag).ok_or_else(|| anyhow!("unexpected release tag '{tag}'"))
}

fn cache_path() -> PathBuf {
    venus_home().join("update-check.json")
}

/// One line to show at startup when a newer release exists. Checks GitHub at most once a day
/// and never takes longer than ~2 s; silent on any failure.
pub async fn notice() -> Option<String> {
    if env_compat("NO_UPDATE_CHECK").is_some() {
        return None;
    }
    let settings = venus_core::config::load(&std::env::current_dir().ok()?, false)
        .ok()?
        .settings;
    if !settings.update_check {
        return None;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let cached: Option<(u64, String)> = std::fs::read_to_string(cache_path())
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| Some((v["checked"].as_u64()?, v["latest"].as_str()?.to_string())));
    let latest = match cached {
        Some((t, v)) if now.saturating_sub(t) < CHECK_EVERY_SECS => parse_tag(&v)?,
        _ => {
            let v = tokio::time::timeout(Duration::from_secs(2), latest(Duration::from_secs(2)))
                .await
                .ok()?
                .ok()?;
            let _ = std::fs::create_dir_all(venus_home());
            let _ = std::fs::write(
                cache_path(),
                serde_json::json!({"checked": now, "latest": v.to_string()}).to_string(),
            );
            v
        }
    };
    (latest > current()).then(|| {
        format!(
            "✦ Venus Code v{latest} is available (you have v{}) — run `venus update`",
            current()
        )
    })
}

fn sha256_hex(b: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(b);
    format!("{:x}", h.finalize())
}

/// Find the `venus` executable inside a release .tar.gz.
fn extract_binary(tgz: &[u8]) -> Result<Vec<u8>> {
    let gz = flate2::read::GzDecoder::new(tgz);
    let mut ar = tar::Archive::new(gz);
    for entry in ar.entries()? {
        let mut e = entry?;
        let path = e.path()?.to_path_buf();
        if path.file_name().and_then(|n| n.to_str()) == Some(exe_name())
            && e.header().entry_type().is_file()
        {
            let mut buf = Vec::new();
            e.read_to_end(&mut buf)?;
            return Ok(buf);
        }
    }
    bail!("the archive does not contain a '{}' binary", exe_name())
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "venus.exe"
    } else {
        "venus"
    }
}

/// Replace the running executable atomically (write next to it, then rename over it).
fn replace_exe(target: &Path, bytes: &[u8]) -> Result<()> {
    let dir = target
        .parent()
        .ok_or_else(|| anyhow!("cannot locate the install directory"))?;
    let tmp = dir.join(format!(".{}.new-{}", exe_name(), std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| {
        anyhow!(
            "cannot write to {} ({e}). Re-run with permission to that directory, or reinstall with the curl installer",
            dir.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(windows)]
    {
        // A running .exe can't be overwritten on Windows, but it can be renamed away.
        let old = target.with_extension("old.exe");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(target, &old)?;
    }
    std::fs::rename(&tmp, target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        anyhow!("could not replace {}: {e}", target.display())
    })?;
    Ok(())
}

/// `venus update [--check] [--version vX.Y.Z]`
pub async fn run(
    check_only: bool,
    version: Option<String>,
    force: bool,
    verify_attestation: bool,
) -> Result<()> {
    let policy = venus_core::managed::load()?;
    if policy
        .as_ref()
        .map(|p| p.disable_self_update)
        .unwrap_or(false)
        && !check_only
    {
        bail!("updates are managed by your organisation; `venus update` is disabled by policy");
    }
    let verify_attestation = verify_attestation
        || policy
            .as_ref()
            .map(|p| p.require_attestation)
            .unwrap_or(false)
        || env_compat("VERIFY_ATTESTATION").is_some();
    let cur = current();
    let wanted = match &version {
        Some(v) => parse_tag(v).ok_or_else(|| anyhow!("'{v}' is not a version like 0.4.1"))?,
        None => latest(Duration::from_secs(20))
            .await
            .context("checking for the latest release")?,
    };
    if check_only {
        if wanted > cur {
            println!("Venus Code v{wanted} is available (you have v{cur}). Run `venus update`.");
        } else {
            println!("You're on the latest version (v{cur}).");
        }
        return Ok(());
    }
    if wanted == cur && !force {
        println!("Already on v{cur}. (Use --force to reinstall it.)");
        return Ok(());
    }
    if wanted < cur && version.is_none() {
        println!("You're on v{cur}, newer than the latest release v{wanted}. Nothing to do.");
        return Ok(());
    }

    let base = match env_compat("DOWNLOAD_BASE") {
        Some(b) => format!("{}/v{wanted}", b.trim_end_matches('/')),
        None => format!("https://github.com/{}/releases/download/v{wanted}", repo()),
    };
    let c = client(Duration::from_secs(300))?;
    let mut last_err = None;
    for target in targets() {
        let asset = format!("venus-{target}.tar.gz");
        println!("▲ downloading Venus Code v{wanted} for {target}");
        let tgz = match fetch_bytes(&c, &format!("{base}/{asset}")).await {
            Ok(b) => b,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        let sums = fetch_bytes(&c, &format!("{base}/{asset}.sha256"))
            .await
            .context("checksum file missing — refusing to install an unverified binary")?;
        let expected = String::from_utf8_lossy(&sums)
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_lowercase();
        let actual = sha256_hex(&tgz);
        if expected.is_empty() || expected != actual {
            bail!("checksum mismatch for {asset}\n  expected: {expected}\n  actual:   {actual}");
        }
        println!("▲ checksum verified ✓");
        if verify_attestation {
            verify_provenance(&tgz, &asset)?;
            println!(
                "▲ build provenance verified ✓ (built by {}'s release workflow)",
                repo()
            );
        }
        let bin = extract_binary(&tgz)?;
        let exe = std::env::current_exe()?;
        let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
        replace_exe(&exe, &bin)?;
        let _ = std::fs::remove_file(cache_path());
        println!("▲ updated {} → v{wanted}", exe.display());
        return Ok(());
    }
    Err(last_err
        .unwrap_or_else(|| anyhow!("no release asset for this platform"))
        .context(format!("download failed from {base}")))
}

/// Check the GitHub artifact attestation: proves the archive was built by this repository's
/// release workflow, not just that it matches a checksum published next to it.
fn verify_provenance(tgz: &[u8], asset: &str) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let f = dir.path().join(asset);
    std::fs::write(&f, tgz)?;
    let o = std::process::Command::new("gh")
        .args(["attestation", "verify", &f.display().to_string(), "--repo", &repo()])
        .output()
        .map_err(|_| anyhow!("attestation verification needs the GitHub CLI (`gh`), logged in with `gh auth login`"))?;
    if !o.status.success() {
        bail!(
            "build provenance could NOT be verified for {asset}; not installing.\n{}",
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_and_targets() {
        assert_eq!(parse_tag("v0.4.1").unwrap(), semver::Version::new(0, 4, 1));
        assert_eq!(
            parse_tag("0.10.0\n").unwrap(),
            semver::Version::new(0, 10, 0)
        );
        assert!(parse_tag("latest").is_none());
        assert!(!targets().is_empty());
    }

    #[test]
    fn extracts_binary_from_release_layout() {
        let mut tgz = vec![];
        {
            let gz = flate2::write::GzEncoder::new(&mut tgz, flate2::Compression::fast());
            let mut b = tar::Builder::new(gz);
            for (name, data) in [
                ("venus-x/README.md", &b"readme"[..]),
                (&format!("venus-x/{}", exe_name())[..], &b"BIN"[..]),
            ] {
                let mut h = tar::Header::new_gnu();
                h.set_size(data.len() as u64);
                h.set_mode(0o755);
                h.set_cksum();
                b.append_data(&mut h, name, data).unwrap();
            }
            b.into_inner().unwrap().finish().unwrap();
        }
        assert_eq!(extract_binary(&tgz).unwrap(), b"BIN");
    }
}
