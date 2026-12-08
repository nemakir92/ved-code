//! Shared HTTP client construction: proxy env vars, system + corporate CA certificates, and
//! readable error chains.
//!
//! * Proxies: HTTPS_PROXY / HTTP_PROXY / ALL_PROXY / NO_PROXY are honoured automatically.
//! * Certificates: Mozilla roots + the OS trust store (/etc/ssl/certs, macOS keychain) are trusted.
//!   Extra PEM bundles (e.g. a corporate TLS-inspection root such as Zscaler) can be added with
//!   VENUS_CA_BUNDLE, SSL_CERT_FILE or NODE_EXTRA_CA_CERTS.

use anyhow::{Context, Result};
use std::time::Duration;

pub const CA_ENV_VARS: &[&str] = &[
    "VENUS_CA_BUNDLE",
    "VECTOR_CA_BUNDLE", // pre-rename name, kept so existing corporate setups keep working
    "SSL_CERT_FILE",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
];

pub fn client_builder() -> Result<reqwest::ClientBuilder> {
    let mut b = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .user_agent(concat!("venus-code/", env!("CARGO_PKG_VERSION")));
    for var in CA_ENV_VARS {
        if let Ok(path) = std::env::var(var) {
            if path.is_empty() {
                continue;
            }
            let pem = std::fs::read(&path)
                .with_context(|| format!("{var}={path}: cannot read CA bundle"))?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem)
                .with_context(|| format!("{var}={path}: not a valid PEM bundle"))?;
            for c in certs {
                b = b.add_root_certificate(c);
            }
        }
    }
    Ok(b)
}

/// "outer: middle: root cause" — reqwest hides the useful part (DNS, TLS, proxy) in `source()`.
pub fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = vec![e.to_string()];
    let mut cur = e.source();
    while let Some(s) = cur {
        let t = s.to_string();
        if !parts.iter().any(|p| p.contains(&t)) {
            parts.push(t);
        }
        cur = s.source();
    }
    parts.join(": ")
}

/// Human hint for common connectivity failures.
pub fn hint(chain: &str) -> Option<&'static str> {
    let c = chain.to_lowercase();
    if c.contains("certificate")
        || c.contains("unknownissuer")
        || c.contains("invalid peer certificate")
        || c.contains("tls")
    {
        Some("TLS certificate not trusted — common behind corporate TLS inspection (Zscaler, Netskope…). Export your company's root CA as PEM and either install it (`sudo cp corp.crt /usr/local/share/ca-certificates/ && sudo update-ca-certificates`) or set VENUS_CA_BUNDLE=/path/corp.pem")
    } else if c.contains("dns")
        || c.contains("failed to lookup")
        || c.contains("name or service not known")
        || c.contains("temporary failure in name resolution")
    {
        Some("DNS lookup failed — check your network / VPN. On WSL, try `cat /etc/resolv.conf` and restart WSL (`wsl --shutdown` from Windows)")
    } else if c.contains("proxy") || c.contains("tunnel") {
        Some("Proxy problem — check HTTPS_PROXY / NO_PROXY (corporate networks often require HTTPS_PROXY=http://proxy.company.com:8080)")
    } else if c.contains("timed out")
        || c.contains("connection refused")
        || c.contains("connect error")
        || c.contains("tcp connect")
    {
        Some("Could not connect — a firewall or proxy may be blocking the API host. If your company uses a proxy, set HTTPS_PROXY. For local models, check the server is running")
    } else {
        None
    }
}

/// Connectivity probe used by `venus doctor`: any HTTP status (even 401/404) proves the network path works.
pub async fn probe(url: &str) -> std::result::Result<u16, String> {
    let client = client_builder()
        .map_err(|e| format!("{e:#}"))?
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| error_chain(&e))?;
    match client.get(url).send().await {
        Ok(r) => Ok(r.status().as_u16()),
        Err(e) => Err(error_chain(&e)),
    }
}

#[cfg(test)]
mod tests {
    use super::hint;
    #[test]
    fn hints() {
        assert!(hint("invalid peer certificate: UnknownIssuer")
            .unwrap()
            .contains("VENUS_CA_BUNDLE"));
        assert!(hint("dns error: failed to lookup address information")
            .unwrap()
            .contains("DNS"));
        assert!(hint("tunnel error: unsuccessful")
            .unwrap()
            .contains("Proxy"));
        assert!(hint("something else").is_none());
    }
}
