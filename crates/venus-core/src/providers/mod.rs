//! Model providers. Add a new backend by implementing `Provider` and registering a `ProviderKind`.

pub mod anthropic;
pub mod mock;
pub mod openai;
pub mod sse;

pub use sse::StreamDelta;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use std::sync::Arc;
use std::time::Duration;

use crate::config::{ProviderKind, Settings};
use crate::types::{CompletionRequest, ModelResponse};

#[async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    async fn complete(&self, req: &CompletionRequest) -> Result<ModelResponse>;
    /// Like `complete`, calling `on` with text as it arrives. Providers without streaming
    /// return the whole reply as one chunk.
    async fn stream(
        &self,
        req: &CompletionRequest,
        on: &(dyn Fn(StreamDelta) + Send + Sync),
    ) -> Result<ModelResponse> {
        let r = self.complete(req).await?;
        let text = r.text();
        if !text.is_empty() {
            on(StreamDelta::Text(text));
        }
        Ok(r)
    }
}

/// Whether a mid-stream error is worth starting the request again for.
pub(crate) fn retryable_stream_error(e: &anyhow::Error) -> bool {
    let s = format!("{e:#}").to_lowercase();
    s.contains("stream interrupted")
        || s.contains("stalled")
        || s.contains("overloaded")
        || s.contains("api_error")
        || s.contains("rate_limit")
}

/// Resolve "provider/model" into a provider instance and the bare model id.
pub fn build(settings: &Settings, spec: &str) -> Result<(Arc<dyn Provider>, String)> {
    if let Some(p) = &settings.managed {
        p.check_model(spec).map_err(|e| anyhow!(e))?;
    }
    let (pname, model) = Settings::provider_and_model(spec);
    let cfg = settings
        .providers
        .get(&pname)
        .ok_or_else(|| {
            anyhow!("unknown provider '{pname}'. Configure it under \"providers\" in settings.json")
        })?
        .clone();
    let api_key = match crate::credentials::resolve(&pname, cfg.api_key_env.as_deref()) {
        Some((k, _)) => Some(k),
        None if cfg.kind == ProviderKind::Mock => None,
        None if key_required(&pname, &cfg) => {
            let var = cfg.api_key_env.as_deref().unwrap_or("an API key");
            return Err(anyhow!(
                "no API key for provider '{pname}'. Run `venus login {pname}` to store one securely, or set {var}"
            ));
        }
        // Local OpenAI-compatible servers usually need no key.
        None => None,
    };
    let p: Arc<dyn Provider> = match cfg.kind {
        ProviderKind::Anthropic => {
            Arc::new(anthropic::AnthropicProvider::new(pname, cfg, api_key)?)
        }
        ProviderKind::Openai => Arc::new(openai::OpenAiProvider::new(pname, cfg, api_key)?),
        ProviderKind::Mock => Arc::new(mock::MockProvider::from_env()?),
    };
    Ok((p, model))
}

/// Hosted providers fail without a key; local servers (ollama, lmstudio, vllm) usually don't need one.
pub fn key_required(name: &str, cfg: &crate::config::ProviderConfig) -> bool {
    cfg.kind == ProviderKind::Anthropic || name == "openai" || name == "openrouter"
}

pub(crate) fn http_client() -> Result<reqwest::Client> {
    Ok(crate::net::client_builder()?
        .timeout(Duration::from_secs(600))
        .build()?)
}

/// POST JSON with retry on 429/5xx/network errors (exponential backoff, honours Retry-After).
pub(crate) async fn post_json_with_retry(
    rb: impl Fn() -> reqwest::RequestBuilder,
    body: &serde_json::Value,
) -> Result<serde_json::Value> {
    let mut delay = Duration::from_millis(800);
    for attempt in 0..4 {
        match rb().json(body).send().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(resp.json().await?);
                }
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(Duration::from_secs);
                let text = resp.text().await.unwrap_or_default();
                let retryable =
                    status.as_u16() == 429 || status.as_u16() == 529 || status.is_server_error();
                if !retryable || attempt == 3 {
                    return Err(anyhow!(
                        "model API error {status}: {}",
                        truncate(&text, 2000)
                    ));
                }
                tokio::time::sleep(retry_after.unwrap_or(delay)).await;
            }
            Err(e) => {
                if attempt == 3 || e.is_builder() {
                    let chain = crate::net::error_chain(&e);
                    let hint = crate::net::hint(&chain)
                        .map(|h| format!("\n  hint: {h}"))
                        .unwrap_or_default();
                    return Err(anyhow!("network error calling model API: {chain}{hint}"));
                }
                tokio::time::sleep(delay).await;
            }
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    }
    unreachable!()
}

pub(crate) fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut end = n;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}
