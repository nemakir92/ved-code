//! Reasoning controls: how much the model thinks before answering, and whether that thinking
//! is shown.
//!
//! One setting maps onto each provider's own controls:
//! * Anthropic, Claude 4.6 and later: adaptive thinking (`thinking.type = "adaptive"`) with
//!   `output_config.effort`. `display` is `"summarized"` when Venus shows thinking, else `"omitted"`.
//! * Anthropic, older Claude models: manual thinking with `budget_tokens` derived from the effort.
//! * OpenAI and compatible servers: `reasoning_effort`; OpenRouter: `reasoning.effort`.
//!   Reasoning text that compatible servers return (`reasoning_content` / `reasoning`) is shown.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// How hard the model should think. Not every provider accepts every level; Venus maps the
/// level to the nearest one the provider understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub const ALL: [Effort; 7] = [
        Effort::None,
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Effort::None => "none",
            Effort::Minimal => "minimal",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }

    /// Token budget for Claude models that use manual thinking.
    pub fn budget_tokens(self) -> u32 {
        match self {
            Effort::None => 0,
            Effort::Minimal => 1_024,
            Effort::Low => 2_048,
            Effort::Medium => 8_192,
            Effort::High => 16_384,
            Effort::Xhigh => 32_000,
            Effort::Max => 63_999,
        }
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Effort {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "none" | "off" => Effort::None,
            "minimal" | "min" => Effort::Minimal,
            "low" => Effort::Low,
            "medium" | "med" => Effort::Medium,
            "high" => Effort::High,
            "xhigh" | "x-high" | "extra-high" => Effort::Xhigh,
            "max" | "maximum" => Effort::Max,
            other => {
                return Err(format!(
                    "unknown effort '{other}' (use none, minimal, low, medium, high, xhigh or max)"
                ))
            }
        })
    }
}

/// Whether the model thinks at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingMode {
    /// The model and provider decide. Claude 4.6+ thinks adaptively; older Claude models don't
    /// think unless an effort is set; OpenAI models use their default effort.
    #[default]
    Auto,
    On,
    Off,
}

impl fmt::Display for ThinkingMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ThinkingMode::Auto => "auto",
            ThinkingMode::On => "on",
            ThinkingMode::Off => "off",
        })
    }
}

impl FromStr for ThinkingMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "default" => ThinkingMode::Auto,
            "on" | "true" | "yes" | "enabled" => ThinkingMode::On,
            "off" | "false" | "no" | "disabled" => ThinkingMode::Off,
            other => {
                return Err(format!(
                    "unknown thinking mode '{other}' (use auto, on or off)"
                ))
            }
        })
    }
}

/// How Claude thinking is requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClaudeStyle {
    /// `thinking: {type: "adaptive"}` + `output_config.effort` (Claude 4.6 and later).
    Adaptive,
    /// `thinking: {type: "enabled", budget_tokens}` (older Claude models).
    Budget,
}

/// The `reasoning` block in settings.json.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ReasoningSettings {
    /// Effort for the main model and teammates. Unset: the model's own default.
    pub effort: Option<Effort>,
    pub thinking: ThinkingMode,
    /// Show the model's (summarised) thinking. Off: Claude omits the text, which makes replies
    /// start sooner; the reasoning still happens and is still billed.
    pub show: bool,
    /// Exact budget for Claude models with manual thinking (overrides the effort mapping).
    pub budget_tokens: Option<u32>,
    /// Force a Claude request style when the automatic detection gets a model wrong.
    pub claude_style: Option<ClaudeStyle>,
    /// Let the keyword "ultrathink" in a prompt raise that turn's effort to max.
    pub keywords: bool,
}

impl Default for ReasoningSettings {
    fn default() -> Self {
        Self {
            effort: None,
            thinking: ThinkingMode::Auto,
            show: true,
            budget_tokens: None,
            claude_style: None,
            keywords: true,
        }
    }
}

/// Partial `reasoning` block in a settings layer.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ReasoningLayer {
    pub effort: Option<Effort>,
    pub thinking: Option<ThinkingMode>,
    pub show: Option<bool>,
    pub budget_tokens: Option<u32>,
    pub claude_style: Option<ClaudeStyle>,
    pub keywords: Option<bool>,
}

impl ReasoningSettings {
    pub fn apply(&mut self, l: ReasoningLayer) {
        if l.effort.is_some() {
            self.effort = l.effort;
        }
        if let Some(v) = l.thinking {
            self.thinking = v;
        }
        if let Some(v) = l.show {
            self.show = v;
        }
        if l.budget_tokens.is_some() {
            self.budget_tokens = l.budget_tokens;
        }
        if l.claude_style.is_some() {
            self.claude_style = l.claude_style;
        }
        if let Some(v) = l.keywords {
            self.keywords = v;
        }
    }

    /// The request-level view for one call.
    pub fn request(&self) -> Reasoning {
        Reasoning {
            effort: self.effort,
            thinking: self.thinking,
            show: self.show,
            budget_tokens: self.budget_tokens,
            claude_style: self.claude_style,
        }
    }

    /// Short description for status lines, e.g. "effort high" or "thinking off".
    pub fn label(&self) -> String {
        match (self.thinking, self.effort) {
            (ThinkingMode::Off, _) | (_, Some(Effort::None)) => "thinking off".into(),
            (_, Some(e)) => format!("effort {e}"),
            (ThinkingMode::On, None) => "thinking on".into(),
            (ThinkingMode::Auto, None) => "effort default".into(),
        }
    }
}

/// Reasoning options attached to one model request.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Reasoning {
    pub effort: Option<Effort>,
    pub thinking: ThinkingMode,
    pub show: bool,
    pub budget_tokens: Option<u32>,
    pub claude_style: Option<ClaudeStyle>,
}

impl Reasoning {
    fn off(&self) -> bool {
        self.thinking == ThinkingMode::Off || self.effort == Some(Effort::None)
    }
}

/// True for Claude models from before adaptive thinking (Claude 3.x, 4, 4.1, 4.5), which need
/// a manual `budget_tokens`. Unknown and newer models are treated as adaptive.
pub fn claude_needs_budget(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    if m.contains("claude-3") {
        return true;
    }
    // claude-{opus,sonnet,haiku}-4, -4-1, -4-5 (optionally with a -YYYYMMDD date or @date suffix)
    let re =
        regex::Regex::new(r"claude-(opus|sonnet|haiku)-4(-[0-5])?([-@]\d{8})?(-v\d+(:\d+)?)?$")
            .expect("static regex");
    re.is_match(&m)
}

/// Adds Anthropic Messages API thinking parameters to `body`. `max_tokens` may be raised so a
/// manual budget fits.
pub fn apply_anthropic(body: &mut serde_json::Value, model: &str, r: &Reasoning) {
    use serde_json::json;
    let style = r.claude_style.unwrap_or(if claude_needs_budget(model) {
        ClaudeStyle::Budget
    } else {
        ClaudeStyle::Adaptive
    });
    let display = if r.show { "summarized" } else { "omitted" };
    // Anthropic-compatible gateways also serve other models: with nothing asked for, leave
    // them alone rather than send a parameter they may reject.
    let untouched = r.thinking == ThinkingMode::Auto && r.effort.is_none();
    if untouched && r.claude_style.is_none() && !model.to_ascii_lowercase().contains("claude") {
        return;
    }
    if r.off() {
        body["thinking"] = json!({"type": "disabled"});
        return;
    }
    match style {
        ClaudeStyle::Adaptive => {
            body["thinking"] = json!({"type": "adaptive", "display": display});
            if let Some(e) = r.effort {
                let level = match e {
                    Effort::None => unreachable!(),
                    Effort::Minimal | Effort::Low => "low",
                    Effort::Medium => "medium",
                    Effort::High => "high",
                    Effort::Xhigh => "xhigh",
                    Effort::Max => "max",
                };
                body["output_config"] = json!({"effort": level});
            }
        }
        ClaudeStyle::Budget => {
            // Older models only think when asked to.
            let budget = match (r.budget_tokens, r.effort, r.thinking) {
                (Some(b), _, _) => b,
                (None, Some(e), _) => e.budget_tokens(),
                (None, None, ThinkingMode::On) => Effort::Medium.budget_tokens(),
                (None, None, _) => return,
            }
            .max(1_024);
            let max = body["max_tokens"].as_u64().unwrap_or(16_000) as u32;
            // budget_tokens must stay below max_tokens; leave room for the answer, within the
            // 64k output limit of these models.
            const OUTPUT_LIMIT: u32 = 64_000;
            let budget = budget.min(OUTPUT_LIMIT - 8_192);
            if max <= budget + 1_024 {
                body["max_tokens"] = json!((budget + 8_192).min(OUTPUT_LIMIT));
            }
            body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
        }
    }
}

/// Adds OpenAI-style reasoning parameters. `openrouter` uses OpenRouter's `reasoning` object.
pub fn apply_openai(body: &mut serde_json::Value, r: &Reasoning, openrouter: bool) {
    use serde_json::json;
    let effort = if r.off() {
        Some(Effort::None)
    } else {
        r.effort
    };
    if openrouter {
        let mut o = json!({});
        if let Some(e) = effort {
            o["effort"] = json!(e.as_str());
        }
        if !r.show {
            o["exclude"] = json!(true);
        }
        if r.thinking == ThinkingMode::On && effort.is_none() {
            o["enabled"] = json!(true);
        }
        if o.as_object().map(|m| !m.is_empty()).unwrap_or(false) {
            body["reasoning"] = o;
        }
    } else if let Some(e) = effort {
        body["reasoning_effort"] = json!(e.as_str());
    }
}

/// Prompt keyword that raises one turn's effort.
pub fn keyword_effort(prompt: &str) -> Option<Effort> {
    let p = prompt.to_ascii_lowercase();
    if p.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == "ultrathink")
    {
        Some(Effort::Max)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_budget_models() {
        for m in [
            "claude-3-7-sonnet-20250219",
            "claude-sonnet-4-20250514",
            "claude-opus-4-1-20250805",
            "claude-sonnet-4-5",
            "claude-haiku-4-5-20251001",
            "claude-opus-4-5@20251101",
        ] {
            assert!(claude_needs_budget(m), "{m}");
        }
        for m in [
            "claude-opus-4-6",
            "claude-sonnet-4-6",
            "claude-opus-4-7",
            "claude-sonnet-5-5",
            "claude-opus-5-5",
            "claude-fable-5-2",
            "some-gateway-alias",
        ] {
            assert!(!claude_needs_budget(m), "{m}");
        }
    }

    #[test]
    fn anthropic_mapping() {
        let mut b = json!({"max_tokens": 16000});
        let r = Reasoning {
            effort: Some(Effort::High),
            show: true,
            ..Default::default()
        };
        apply_anthropic(&mut b, "claude-sonnet-5-5", &r);
        assert_eq!(
            b["thinking"],
            json!({"type":"adaptive","display":"summarized"})
        );
        assert_eq!(b["output_config"]["effort"], "high");

        let mut b = json!({"max_tokens": 16000});
        let max = Reasoning {
            effort: Some(Effort::Max),
            ..Default::default()
        };
        apply_anthropic(&mut b, "claude-sonnet-4-5", &max);
        assert!(b["max_tokens"].as_u64().unwrap() <= 64_000);
        assert!(
            b["thinking"]["budget_tokens"].as_u64().unwrap() < b["max_tokens"].as_u64().unwrap()
        );

        let mut b = json!({"max_tokens": 16000});
        apply_anthropic(&mut b, "claude-sonnet-4-5", &r);
        assert_eq!(b["thinking"]["type"], "enabled");
        assert_eq!(b["thinking"]["budget_tokens"], 16384);
        assert!(b["max_tokens"].as_u64().unwrap() > 16384 + 1024);
        assert!(b.get("output_config").is_none());

        // Older models don't think by default.
        let mut b = json!({"max_tokens": 16000});
        apply_anthropic(&mut b, "claude-sonnet-4-5", &Reasoning::default());
        assert!(b.get("thinking").is_none());

        let mut b = json!({"max_tokens": 16000});
        let off = Reasoning {
            thinking: ThinkingMode::Off,
            ..Default::default()
        };
        apply_anthropic(&mut b, "claude-opus-5-5", &off);
        assert_eq!(b["thinking"], json!({"type":"disabled"}));

        let mut b = json!({"max_tokens": 16000});
        let hidden = Reasoning {
            show: false,
            ..Default::default()
        };
        apply_anthropic(&mut b, "claude-opus-5-5", &hidden);
        assert_eq!(b["thinking"]["display"], "omitted");
        assert!(b.get("output_config").is_none());
    }

    #[test]
    fn non_claude_models_on_anthropic_gateways_are_left_alone() {
        let mut b = json!({"max_tokens": 1000});
        apply_anthropic(
            &mut b,
            "glm-4.6",
            &Reasoning {
                show: true,
                ..Default::default()
            },
        );
        assert!(b.get("thinking").is_none());
        // An explicit effort is still sent.
        apply_anthropic(
            &mut b,
            "glm-4.6",
            &Reasoning {
                effort: Some(Effort::High),
                show: true,
                ..Default::default()
            },
        );
        assert_eq!(b["output_config"]["effort"], "high");
    }

    #[test]
    fn openai_mapping() {
        let r = Reasoning {
            effort: Some(Effort::Xhigh),
            show: true,
            ..Default::default()
        };
        let mut b = json!({});
        apply_openai(&mut b, &r, false);
        assert_eq!(b["reasoning_effort"], "xhigh");
        let mut b = json!({});
        apply_openai(&mut b, &r, true);
        assert_eq!(b["reasoning"]["effort"], "xhigh");
        let mut b = json!({});
        apply_openai(
            &mut b,
            &Reasoning {
                show: true,
                ..Default::default()
            },
            false,
        );
        assert_eq!(b, json!({}));
        let mut b = json!({});
        apply_openai(
            &mut b,
            &Reasoning {
                thinking: ThinkingMode::Off,
                ..Default::default()
            },
            false,
        );
        assert_eq!(b["reasoning_effort"], "none");
    }

    #[test]
    fn parsing_and_keywords() {
        assert_eq!("XHigh".parse::<Effort>().unwrap(), Effort::Xhigh);
        assert!("huge".parse::<Effort>().is_err());
        assert_eq!("off".parse::<ThinkingMode>().unwrap(), ThinkingMode::Off);
        assert_eq!(
            keyword_effort("please ultrathink about this"),
            Some(Effort::Max)
        );
        assert_eq!(keyword_effort("ultrathinking"), None);
        let s: ReasoningSettings = serde_json::from_str(r#"{"effort":"low"}"#).unwrap();
        assert_eq!(s.effort, Some(Effort::Low));
        assert!(s.show);
        assert_eq!(s.label(), "effort low");
    }
}
