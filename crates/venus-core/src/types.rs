//! Provider-neutral message model. Every provider adapter translates to/from these types,
//! so the rest of the harness never depends on one vendor's wire format.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ImageData {
    pub media_type: String,
    /// base64-encoded bytes
    pub data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        image: ImageData,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageData>,
    },
    /// The model's reasoning. Claude returns it with a `signature` (or, when redacted, only
    /// encrypted `redacted` data) that must be sent back unchanged in later requests; reasoning
    /// text from OpenAI-compatible servers has neither and is only shown.
    Thinking {
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        redacted: Option<String>,
    },
}

impl ContentBlock {
    pub fn is_thinking(&self) -> bool {
        matches!(self, ContentBlock::Thinking { .. })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

impl Message {
    pub fn user_text(t: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::Text { text: t.into() }],
        }
    }
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|b| {
                if let ContentBlock::Text { text } = b {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("")
    }
    pub fn has_tool_result(&self) -> bool {
        self.content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
    }
    /// Rough token estimate (chars/4) used for compaction decisions.
    pub fn approx_tokens(&self) -> usize {
        self.content
            .iter()
            .map(|b| match b {
                ContentBlock::Text { text } => text.len(),
                ContentBlock::Image { .. } => 6000,
                ContentBlock::ToolUse { input, .. } => input.to_string().len(),
                ContentBlock::ToolResult {
                    content, images, ..
                } => content.len() + images.len() * 6000,
                ContentBlock::Thinking {
                    text,
                    signature,
                    redacted,
                } => {
                    text.len()
                        + signature.as_ref().map(|s| s.len() / 3).unwrap_or(0)
                        + redacted.as_ref().map(|s| s.len() / 3).unwrap_or(0)
                }
            })
            .sum::<usize>()
            / 4
            + 4
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Usage {
    /// All prompt tokens, cached ones included (= the size of the context sent).
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Part of `input_tokens` served from the provider's prompt cache (billed cheaper).
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Part of `input_tokens` written to the prompt cache (billed at a premium).
    #[serde(default)]
    pub cache_write_tokens: u64,
    /// Part of `output_tokens` spent on reasoning (already included in `output_tokens`).
    #[serde(default)]
    pub reasoning_tokens: u64,
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, o: Self) {
        self.input_tokens += o.input_tokens;
        self.output_tokens += o.output_tokens;
        self.cache_read_tokens += o.cache_read_tokens;
        self.cache_write_tokens += o.cache_write_tokens;
        self.reasoning_tokens += o.reasoning_tokens;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Other,
}

#[derive(Debug, Clone)]
pub struct ModelResponse {
    pub content: Vec<ContentBlock>,
    pub stop_reason: StopReason,
    pub usage: Usage,
}

impl ModelResponse {
    /// All reasoning text joined.
    pub fn thinking(&self) -> String {
        self.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Thinking { text, .. } if !text.is_empty() => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// All text blocks joined.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct CompletionRequest {
    pub model: String,
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: u32,
    /// Stable id for this conversation, so providers can route repeated prefixes to a cache.
    pub cache_key: Option<String>,
    /// Reasoning options; `None` sends no reasoning parameters (the provider's defaults).
    pub reasoning: Option<crate::reasoning::Reasoning>,
}

/// Events emitted by the agent. Every surface (CLI, headless JSON, SDKs, IDE bridges)
/// renders these; the core never prints directly.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    SessionStart {
        session_id: String,
        model: String,
        cwd: String,
    },
    AssistantText {
        agent: String,
        text: String,
    },
    /// Part of a reply still being written (only when streaming). `AssistantText` follows with
    /// the whole text.
    TextDelta {
        agent: String,
        text: String,
    },
    /// The stream restarted after a network hiccup: discard the partial text shown so far.
    StreamReset {
        agent: String,
    },
    /// The model's reasoning for this step (when the provider returns it and `reasoning.show`
    /// is on). Arrives before the step's `AssistantText` / tool calls.
    Thinking {
        agent: String,
        text: String,
    },
    /// Part of the reasoning still being written (only when streaming); `Thinking` follows.
    ThinkingDelta {
        agent: String,
        text: String,
    },
    ToolStart {
        agent: String,
        id: String,
        name: String,
        input: Value,
    },
    ToolEnd {
        agent: String,
        id: String,
        name: String,
        output: String,
        is_error: bool,
    },
    PermissionDenied {
        agent: String,
        tool: String,
        reason: String,
    },
    Usage {
        agent: String,
        usage: Usage,
        /// "provider/model" that produced this usage (for cost accounting).
        #[serde(default)]
        model: String,
    },
    Compacted {
        before_tokens: usize,
        after_tokens: usize,
    },
    Notice {
        message: String,
    },
    /// Team member lifecycle: running | idle | stopped
    AgentStatus {
        agent: String,
        status: String,
        detail: String,
    },
    TeamMessage {
        from: String,
        to: String,
        text: String,
    },
    TaskUpdated {
        task: Value,
    },
    Done {
        agent: String,
        result: String,
        turns: usize,
    },
}
