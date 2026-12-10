//! Model prices for the cost display (USD per million tokens).
//!
//! The built-in table covers the current Anthropic and OpenAI models; anything else (local
//! models, OpenRouter, a future model) can be priced in settings.json:
//!
//! ```json
//! { "pricing": { "openrouter/deepseek/deepseek-v4": { "input": 0.3, "output": 1.2 } } }
//! ```
//! Keys match the full "provider/model" spec first, then the bare model id. Local providers
//! (ollama, lmstudio, vllm, mock) cost nothing.

use serde::{Deserialize, Serialize};

use crate::config::Settings;
use crate::types::Usage;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Price {
    /// Uncached prompt tokens.
    pub input: f64,
    pub output: f64,
    /// Prompt tokens read from the cache. Defaults to 10% of `input`.
    #[serde(default)]
    pub cache_read: Option<f64>,
    /// Prompt tokens written to the cache. Defaults to 125% of `input`.
    #[serde(default)]
    pub cache_write: Option<f64>,
}

const fn p(input: f64, output: f64, cache_read: f64, cache_write: f64) -> Price {
    Price {
        input,
        output,
        cache_read: Some(cache_read),
        cache_write: Some(cache_write),
    }
}

/// (model-id prefix, price). Longest matching prefix wins, so dated snapshots
/// ("claude-sonnet-5-5-20260928") resolve to their family.
const BUILTIN: &[(&str, Price)] = &[
    // Anthropic — standard API rates, December 2026.
    ("claude-fable-5", p(8.0, 40.0, 0.80, 10.0)),
    ("claude-mythos-5", p(8.0, 40.0, 0.80, 10.0)),
    ("claude-opus-5-5", p(4.0, 20.0, 0.20, 5.0)),
    ("claude-opus-5", p(5.0, 25.0, 0.50, 6.25)),
    ("claude-sonnet-5-5", p(2.0, 10.0, 0.10, 2.5)),
    ("claude-sonnet-5", p(2.0, 10.0, 0.20, 2.5)),
    ("claude-haiku-5-5", p(0.10, 0.50, 0.01, 0.125)),
    ("claude-opus-4", p(5.0, 25.0, 0.50, 6.25)),
    ("claude-sonnet-4", p(3.0, 15.0, 0.30, 3.75)),
    ("claude-haiku-4", p(1.0, 5.0, 0.10, 1.25)),
    // OpenAI.
    ("gpt-5.5-pro", p(30.0, 180.0, 30.0, 30.0)),
    ("gpt-5.5", p(5.0, 30.0, 0.50, 5.0)),
    ("gpt-5.4", p(2.5, 15.0, 0.25, 2.5)),
];

const FREE_PROVIDERS: &[&str] = &["ollama", "lmstudio", "vllm", "mock"];

/// Price for a "provider/model" spec, or None if unknown (the UI then shows tokens only).
pub fn lookup(settings: &Settings, spec: &str) -> Option<Price> {
    let (provider, model) = Settings::provider_and_model(spec);
    if let Some(p) = settings
        .pricing
        .get(spec)
        .or_else(|| settings.pricing.get(&model))
    {
        return Some(*p);
    }
    if FREE_PROVIDERS.contains(&provider.as_str()) {
        return Some(p(0.0, 0.0, 0.0, 0.0));
    }
    // OpenRouter ids look like "anthropic/claude-opus-5-5": price by the last segment.
    let bare = model.rsplit('/').next().unwrap_or(&model);
    BUILTIN
        .iter()
        .filter(|(prefix, _)| bare.starts_with(prefix))
        .max_by_key(|(prefix, _)| prefix.len())
        .map(|(_, p)| *p)
}

/// Cost in USD of one usage record.
pub fn cost(u: &Usage, p: &Price) -> f64 {
    let cached = u.cache_read_tokens + u.cache_write_tokens;
    let plain_in = u.input_tokens.saturating_sub(cached) as f64;
    let read = p.cache_read.unwrap_or(p.input * 0.1);
    let write = p.cache_write.unwrap_or(p.input * 1.25);
    (plain_in * p.input
        + u.cache_read_tokens as f64 * read
        + u.cache_write_tokens as f64 * write
        + u.output_tokens as f64 * p.output)
        / 1_000_000.0
}

/// "$0.42", "$0.0031", "$12.10".
pub fn format_usd(v: f64) -> String {
    if v == 0.0 {
        "$0.00".into()
    } else if v < 0.01 {
        format!("${v:.4}")
    } else {
        format!("${v:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_and_overrides() {
        let mut s = Settings::default();
        let sonnet = lookup(&s, "anthropic/claude-sonnet-5-5").unwrap();
        assert_eq!(sonnet.input, 2.0);
        // Dated snapshot resolves to its family; the longest prefix wins over "claude-opus-5".
        assert_eq!(
            lookup(&s, "anthropic/claude-opus-5-5-20260922")
                .unwrap()
                .input,
            4.0
        );
        assert_eq!(
            lookup(&s, "openrouter/anthropic/claude-haiku-5-5")
                .unwrap()
                .output,
            0.5
        );
        assert_eq!(lookup(&s, "ollama/qwen3-coder").unwrap().input, 0.0);
        assert!(lookup(&s, "openrouter/some/unknown-model").is_none());
        s.pricing.insert(
            "openrouter/some/unknown-model".into(),
            Price {
                input: 1.0,
                output: 2.0,
                cache_read: None,
                cache_write: None,
            },
        );
        assert_eq!(
            lookup(&s, "openrouter/some/unknown-model").unwrap().output,
            2.0
        );
    }

    #[test]
    fn cache_aware_cost() {
        let p = p(2.0, 10.0, 0.10, 2.5);
        let u = Usage {
            input_tokens: 100_000,
            output_tokens: 2_000,
            cache_read_tokens: 90_000,
            cache_write_tokens: 5_000,
            reasoning_tokens: 0,
        };
        // 5k plain * 2 + 90k * 0.10 + 5k * 2.5 + 2k * 10  (per million)
        let want = (5_000.0 * 2.0 + 90_000.0 * 0.10 + 5_000.0 * 2.5 + 2_000.0 * 10.0) / 1e6;
        assert!((cost(&u, &p) - want).abs() < 1e-12);
        assert_eq!(format_usd(0.0515), "$0.05");
        assert_eq!(format_usd(0.0031), "$0.0031");
    }
}
