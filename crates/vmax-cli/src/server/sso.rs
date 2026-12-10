//! Single sign-on with OpenID Connect: Amazon Cognito (with Google Workspace behind it), Google
//! directly, or any standard provider.
//!
//! Authorization-code flow with PKCE (S256), `state` bound to the browser by a cookie, and a
//! `nonce` checked in the ID token. ID tokens are verified with the provider's published keys
//! (RS256 only), and their issuer, audience, expiry and nonce are checked. People are let in only
//! when their verified email is in an allowed domain (and, for Google Workspace, the `hd` claim
//! matches). An account is bound to the provider's subject on first sign-in, so a reassigned
//! email address can't take over an existing account.

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;

use super::crypto;
use super::db::now;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SsoCfg {
    /// The provider's issuer URL, e.g.
    /// "https://cognito-idp.ap-south-1.amazonaws.com/ap-south-1_AbCdEf" or "https://accounts.google.com".
    pub issuer: String,
    pub client_id: String,
    /// Environment variable holding the client secret (empty for public clients).
    pub client_secret_env: String,
    /// Email domains allowed in, e.g. ["yourcompany.com"]. Required.
    pub allowed_domains: Vec<String>,
    /// Also require the Google Workspace `hd` (or Cognito `custom:hd`) claim to be an allowed
    /// domain. Stops personal Google accounts that use a company address.
    pub require_hd: bool,
    /// Emails that are made admins when they sign in.
    pub admins: Vec<String>,
    /// Create an account on first sign-in (otherwise an admin adds people first).
    pub auto_create: bool,
    /// Text of the sign-in button.
    pub label: String,
    /// Cognito: skip its chooser and go straight to this identity provider (e.g. "Google").
    pub identity_provider: Option<String>,
    /// Who may still sign in with a password: "admins" (break-glass), "all" or "none".
    pub password_login: String,
    pub scopes: Vec<String>,
}

impl Default for SsoCfg {
    fn default() -> Self {
        SsoCfg {
            issuer: String::new(),
            client_id: String::new(),
            client_secret_env: "VMAX_SSO_CLIENT_SECRET".into(),
            allowed_domains: vec![],
            require_hd: true,
            admins: vec![],
            auto_create: true,
            label: "Sign in with Google".into(),
            identity_provider: None,
            password_login: "admins".into(),
            scopes: vec!["openid".into(), "email".into(), "profile".into()],
        }
    }
}

/// https, or plain http to this machine (for local testing only).
pub fn secure_url(u: &str) -> bool {
    u.starts_with("https://")
        || u.starts_with("http://127.0.0.1")
        || u.starts_with("http://localhost")
}

impl SsoCfg {
    pub fn check(&self) -> Result<()> {
        if !secure_url(&self.issuer) {
            bail!("sso.issuer must be an https URL");
        }
        if self.client_id.is_empty() {
            bail!("sso.client_id is empty");
        }
        if self.allowed_domains.is_empty() {
            bail!("sso.allowed_domains is empty: list your company's email domain(s)");
        }
        if !matches!(self.password_login.as_str(), "admins" | "all" | "none") {
            bail!("sso.password_login must be admins, all or none");
        }
        Ok(())
    }

    fn secret(&self) -> Option<String> {
        (!self.client_secret_env.is_empty())
            .then(|| std::env::var(&self.client_secret_env).ok())
            .flatten()
            .filter(|s| !s.is_empty())
    }

    pub fn is_admin(&self, email: &str) -> bool {
        self.admins.iter().any(|a| a.eq_ignore_ascii_case(email))
    }
}

#[derive(Clone)]
struct Discovery {
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
}

struct Pending {
    nonce: String,
    verifier: String,
    next: String,
    created: i64,
}

/// What a verified sign-in tells us.
#[derive(Debug, Clone)]
pub struct Identity {
    pub subject: String,
    pub email: String,
    pub name: String,
}

/// kid → (n, e) in base64url, and when they were fetched.
type Jwks = (HashMap<String, (String, String)>, i64);

#[derive(Default)]
pub struct Sso {
    discovery: Mutex<Option<(Discovery, i64)>>,
    /// kid → (n, e) in base64url
    jwks: Mutex<Jwks>,
    pending: Mutex<HashMap<String, Pending>>,
}

/// A safe place to return to after sign-in: a path on this site.
pub fn safe_next(next: &str) -> String {
    if next.starts_with('/') && !next.starts_with("//") && !next.contains('\\') && next.len() < 512
    {
        next.to_string()
    } else {
        "/app".to_string()
    }
}

fn pct(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl Sso {
    async fn discovery(&self, cfg: &SsoCfg, client: &reqwest::Client) -> Result<Discovery> {
        if let Some((d, at)) = self.discovery.lock().unwrap().clone() {
            if now() - at < 3600 {
                return Ok(d);
            }
        }
        let url = format!(
            "{}/.well-known/openid-configuration",
            cfg.issuer.trim_end_matches('/')
        );
        let v: Value = client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .with_context(|| format!("reading {url}"))?;
        if v["issuer"].as_str().map(|i| i.trim_end_matches('/'))
            != Some(cfg.issuer.trim_end_matches('/'))
        {
            bail!("the provider's discovery document names a different issuer");
        }
        let s = |k: &str| -> Result<String> {
            let u = v[k]
                .as_str()
                .ok_or_else(|| anyhow!("discovery has no {k}"))?;
            if !secure_url(u) {
                bail!("{k} is not https");
            }
            Ok(u.to_string())
        };
        let d = Discovery {
            authorization_endpoint: s("authorization_endpoint")?,
            token_endpoint: s("token_endpoint")?,
            jwks_uri: s("jwks_uri")?,
        };
        *self.discovery.lock().unwrap() = Some((d.clone(), now()));
        Ok(d)
    }

    async fn key(
        &self,
        kid: &str,
        d: &Discovery,
        client: &reqwest::Client,
    ) -> Result<(String, String)> {
        {
            let j = self.jwks.lock().unwrap();
            if let Some(k) = j.0.get(kid) {
                return Ok(k.clone());
            }
            // Unknown key: refresh, but not more than once a minute.
            if now() - j.1 < 60 {
                bail!("the sign-in token was signed with an unknown key");
            }
        }
        let v: Value = client
            .get(&d.jwks_uri)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let mut m = HashMap::new();
        for k in v["keys"].as_array().into_iter().flatten() {
            if k["kty"] == "RSA" && k["use"].as_str().unwrap_or("sig") == "sig" {
                if let (Some(id), Some(n), Some(e)) =
                    (k["kid"].as_str(), k["n"].as_str(), k["e"].as_str())
                {
                    m.insert(id.to_string(), (n.to_string(), e.to_string()));
                }
            }
        }
        let found = m.get(kid).cloned();
        *self.jwks.lock().unwrap() = (m, now());
        found.ok_or_else(|| anyhow!("the sign-in token was signed with an unknown key"))
    }

    /// Start a sign-in: returns (redirect URL, state for the browser cookie).
    pub async fn start(
        &self,
        cfg: &SsoCfg,
        client: &reqwest::Client,
        redirect_uri: &str,
        next: &str,
    ) -> Result<(String, String)> {
        let d = self.discovery(cfg, client).await?;
        let state = crypto::token();
        let nonce = crypto::token();
        let verifier = format!("{}{}", crypto::token(), crypto::token());
        let challenge = B64URL.encode(Sha256::digest(verifier.as_bytes()));
        {
            let mut p = self.pending.lock().unwrap();
            p.retain(|_, v| now() - v.created < 600);
            if p.len() > 10_000 {
                bail!("too many sign-ins in progress; try again shortly");
            }
            p.insert(
                state.clone(),
                Pending {
                    nonce: nonce.clone(),
                    verifier,
                    next: safe_next(next),
                    created: now(),
                },
            );
        }
        let mut url = format!(
            "{}{}response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&nonce={}&code_challenge={}&code_challenge_method=S256",
            d.authorization_endpoint,
            if d.authorization_endpoint.contains('?') { "&" } else { "?" },
            pct(&cfg.client_id),
            pct(redirect_uri),
            pct(&cfg.scopes.join(" ")),
            state,
            nonce,
            challenge,
        );
        if let Some(idp) = &cfg.identity_provider {
            url.push_str(&format!("&identity_provider={}", pct(idp)));
        }
        if cfg.issuer.starts_with("https://accounts.google.com") && cfg.allowed_domains.len() == 1 {
            url.push_str(&format!("&hd={}", pct(&cfg.allowed_domains[0])));
        }
        Ok((url, state))
    }

    /// Finish a sign-in. `cookie_state` is the state cookie from the browser.
    pub async fn finish(
        &self,
        cfg: &SsoCfg,
        client: &reqwest::Client,
        redirect_uri: &str,
        code: &str,
        state: &str,
        cookie_state: Option<&str>,
    ) -> Result<(Identity, String)> {
        if cookie_state
            .map(|c| c.len() != state.len() || !c.bytes().zip(state.bytes()).all(|(a, b)| a == b))
            .unwrap_or(true)
        {
            bail!("this sign-in was started in another browser or has expired; start again");
        }
        let p = self
            .pending
            .lock()
            .unwrap()
            .remove(state)
            .filter(|p| now() - p.created < 600)
            .ok_or_else(|| anyhow!("this sign-in has expired; start again"))?;
        let d = self.discovery(cfg, client).await?;
        let mut form = vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", code.to_string()),
            ("redirect_uri", redirect_uri.to_string()),
            ("code_verifier", p.verifier.clone()),
        ];
        let mut rb = client.post(&d.token_endpoint);
        match cfg.secret() {
            Some(sec) => rb = rb.basic_auth(&cfg.client_id, Some(sec)),
            None => form.push(("client_id", cfg.client_id.clone())),
        }
        let resp = rb.form(&form).send().await?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            bail!(
                "the sign-in provider refused the code ({}: {})",
                status.as_u16(),
                v["error"].as_str().unwrap_or("")
            );
        }
        let idt = v["id_token"]
            .as_str()
            .ok_or_else(|| anyhow!("no ID token in the answer"))?;
        let claims = self.verify(cfg, &d, client, idt).await?;
        if claims["nonce"].as_str() != Some(p.nonce.as_str()) {
            bail!("the sign-in token doesn't belong to this sign-in (nonce)");
        }
        let id = identity(cfg, &claims)?;
        Ok((id, p.next))
    }

    async fn verify(
        &self,
        cfg: &SsoCfg,
        d: &Discovery,
        client: &reqwest::Client,
        jwt: &str,
    ) -> Result<Value> {
        let parts: Vec<&str> = jwt.split('.').collect();
        if parts.len() != 3 {
            bail!("malformed ID token");
        }
        let header: Value = serde_json::from_slice(&B64URL.decode(parts[0])?)?;
        if header["alg"] != "RS256" {
            bail!("unsupported token algorithm");
        }
        let kid = header["kid"]
            .as_str()
            .ok_or_else(|| anyhow!("token has no key id"))?;
        let (n, e) = self.key(kid, d, client).await?;
        let key = ring::signature::RsaPublicKeyComponents {
            n: B64URL.decode(n)?,
            e: B64URL.decode(e)?,
        };
        let sig = B64URL.decode(parts[2])?;
        let signed = format!("{}.{}", parts[0], parts[1]);
        key.verify(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            signed.as_bytes(),
            &sig,
        )
        .map_err(|_| anyhow!("the sign-in token's signature is not valid"))?;
        let claims: Value = serde_json::from_slice(&B64URL.decode(parts[1])?)?;
        check_claims(cfg, &claims, now())?;
        Ok(claims)
    }
}

/// Issuer, audience and time checks.
pub fn check_claims(cfg: &SsoCfg, c: &Value, t: i64) -> Result<()> {
    if c["iss"].as_str().map(|i| i.trim_end_matches('/')) != Some(cfg.issuer.trim_end_matches('/'))
    {
        bail!("the sign-in token comes from another issuer");
    }
    let aud_ok = match &c["aud"] {
        Value::String(a) => a == &cfg.client_id,
        Value::Array(a) => a.iter().any(|x| x == cfg.client_id.as_str()),
        _ => false,
    };
    if !aud_ok {
        bail!("the sign-in token is for another application");
    }
    let exp = c["exp"]
        .as_i64()
        .ok_or_else(|| anyhow!("token has no expiry"))?;
    if exp < t - 60 {
        bail!("the sign-in token has expired");
    }
    if c["iat"].as_i64().map(|i| i > t + 300).unwrap_or(false) {
        bail!("the sign-in token is from the future");
    }
    Ok(())
}

/// Who signed in, and are they allowed? (Email verified and in an allowed domain.)
pub fn identity(cfg: &SsoCfg, c: &Value) -> Result<Identity> {
    let email = c["email"].as_str().unwrap_or("").trim().to_lowercase();
    let verified =
        matches!(&c["email_verified"], Value::Bool(true)) || c["email_verified"] == "true";
    if email.is_empty() || !verified {
        bail!("your sign-in didn't include a verified email address");
    }
    let domain = email.rsplit_once('@').map(|(_, d)| d).unwrap_or("");
    let allowed = |d: &str| {
        cfg.allowed_domains
            .iter()
            .any(|a| a.eq_ignore_ascii_case(d))
    };
    if !allowed(domain) {
        bail!("{email} is not in an allowed domain");
    }
    if cfg.require_hd {
        let hd = c["hd"]
            .as_str()
            .or_else(|| c["custom:hd"].as_str())
            .unwrap_or("");
        if !allowed(hd) {
            bail!("sign in with your company Google Workspace account (not a personal account)");
        }
    }
    let subject = c["sub"].as_str().unwrap_or("").to_string();
    if subject.is_empty() {
        bail!("token has no subject");
    }
    let name = c["name"]
        .as_str()
        .map(String::from)
        .or_else(|| {
            let g = c["given_name"].as_str().unwrap_or("");
            let f = c["family_name"].as_str().unwrap_or("");
            let s = format!("{g} {f}").trim().to_string();
            (!s.is_empty()).then_some(s)
        })
        .unwrap_or_default();
    // Cognito subjects are per user pool; keep the issuer in the binding.
    Ok(Identity {
        subject: format!("{}|{subject}", cfg.issuer.trim_end_matches('/')),
        email,
        name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg() -> SsoCfg {
        SsoCfg {
            issuer: "https://idp.example".into(),
            client_id: "abc".into(),
            allowed_domains: vec!["acme.com".into()],
            ..Default::default()
        }
    }

    #[test]
    fn claims_and_identity() {
        let c = cfg();
        let good = json!({"iss": "https://idp.example", "aud": "abc", "exp": 1000, "iat": 900, "sub": "s1",
                          "email": "Ana@Acme.com", "email_verified": "true", "custom:hd": "acme.com", "name": "Ana"});
        check_claims(&c, &good, 950).unwrap();
        assert!(check_claims(&c, &good, 2000).is_err());
        let mut v = good.clone();
        v["aud"] = json!(["other"]);
        assert!(check_claims(&c, &v, 950).is_err());
        v = good.clone();
        v["iss"] = json!("https://evil.example");
        assert!(check_claims(&c, &v, 950).is_err());
        let id = identity(&c, &good).unwrap();
        assert_eq!(
            (id.email.as_str(), id.subject.as_str()),
            ("ana@acme.com", "https://idp.example|s1")
        );
        for (k, bad) in [
            ("email", json!("ana@evil.com")),
            ("email_verified", json!(false)),
            ("custom:hd", json!("gmail.com")),
        ] {
            let mut v = good.clone();
            v[k] = bad;
            assert!(identity(&c, &v).is_err(), "{k}");
        }
        assert_eq!(safe_next("//evil.com"), "/app");
        assert_eq!(safe_next("/cli?code=AB"), "/cli?code=AB");
        assert_eq!(safe_next("https://evil.com"), "/app");
    }
}
