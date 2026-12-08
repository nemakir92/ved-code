//! Anthropic Messages API adapter.

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

use super::{http_client, post_json_with_retry, Provider};
use crate::config::ProviderConfig;
use crate::types::*;

pub struct AnthropicProvider {
    name: String,
    cfg: ProviderConfig,
    key: Option<String>,
    http: reqwest::Client,
}

impl AnthropicProvider {
    pub fn new(name: String, cfg: ProviderConfig, key: Option<String>) -> Result<Self> {
        Ok(Self {
            name,
            cfg,
            key,
            http: http_client()?,
        })
    }
}

fn image_json(i: &ImageData) -> Value {
    json!({"type":"image","source":{"type":"base64","media_type":i.media_type,"data":i.data}})
}

pub fn to_wire(messages: &[Message]) -> Vec<Value> {
    messages
        .iter()
        .map(|m| {
            let content: Vec<Value> = m
                .content
                .iter()
                .map(|b| match b {
                    ContentBlock::Text { text } => json!({"type":"text","text":text}),
                    ContentBlock::Image { image } => image_json(image),
                    ContentBlock::ToolUse { id, name, input } => json!({"type":"tool_use","id":id,"name":name,"input":input}),
                    ContentBlock::ToolResult { tool_use_id, content, is_error, images } => {
                        let mut parts = vec![json!({"type":"text","text": if content.is_empty() { "(no output)" } else { content }})];
                        parts.extend(images.iter().map(image_json));
                        json!({"type":"tool_result","tool_use_id":tool_use_id,"content":parts,"is_error":is_error})
                    }
                })
                .collect();
            json!({"role": match m.role { Role::User => "user", Role::Assistant => "assistant" }, "content": content})
        })
        .collect()
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        &self.name
    }

    async fn complete(&self, req: &CompletionRequest) -> Result<ModelResponse> {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({"name":t.name,"description":t.description,"input_schema":t.input_schema}))
            .collect();
        let mut messages = to_wire(&req.messages);
        // Prompt caching: mark the last message so the growing prefix is cached between turns.
        if let Some(last) = messages
            .last_mut()
            .and_then(|m| m["content"].as_array_mut())
            .and_then(|c| c.last_mut())
        {
            last["cache_control"] = json!({"type":"ephemeral"});
        }
        let mut body = json!({
            "model": req.model,
            "max_tokens": req.max_tokens,
            "system": [{"type":"text","text":req.system,"cache_control":{"type":"ephemeral"}}],
            "messages": messages,
        });
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools);
        }
        let base = self
            .cfg
            .base_url
            .clone()
            .unwrap_or_else(|| "https://api.anthropic.com".into());
        let url = format!("{}/v1/messages", base.trim_end_matches('/'));
        let v = post_json_with_retry(
            || {
                let mut rb = self
                    .http
                    .post(&url)
                    .header("anthropic-version", "2023-06-01");
                if let Some(k) = &self.key {
                    rb = rb.header("x-api-key", k);
                }
                for (h, val) in &self.cfg.extra_headers {
                    rb = rb.header(h, val);
                }
                rb
            },
            &body,
        )
        .await?;
        parse_response(&v)
    }
}

pub fn parse_response(v: &Value) -> Result<ModelResponse> {
    let arr = v["content"]
        .as_array()
        .ok_or_else(|| anyhow!("unexpected Anthropic response: {v}"))?;
    let mut content = vec![];
    for b in arr {
        match b["type"].as_str() {
            Some("text") => content.push(ContentBlock::Text {
                text: b["text"].as_str().unwrap_or("").into(),
            }),
            Some("tool_use") => content.push(ContentBlock::ToolUse {
                id: b["id"].as_str().unwrap_or("").into(),
                name: b["name"].as_str().unwrap_or("").into(),
                input: b["input"].clone(),
            }),
            _ => {} // thinking / server-tool blocks are ignored in phase 1
        }
    }
    let stop_reason = match v["stop_reason"].as_str() {
        Some("end_turn") | Some("stop_sequence") => StopReason::EndTurn,
        Some("tool_use") => StopReason::ToolUse,
        Some("max_tokens") => StopReason::MaxTokens,
        _ => StopReason::Other,
    };
    let u = &v["usage"];
    let usage = Usage {
        input_tokens: u["input_tokens"].as_u64().unwrap_or(0)
            + u["cache_read_input_tokens"].as_u64().unwrap_or(0)
            + u["cache_creation_input_tokens"].as_u64().unwrap_or(0),
        output_tokens: u["output_tokens"].as_u64().unwrap_or(0),
        cache_read_tokens: u["cache_read_input_tokens"].as_u64().unwrap_or(0),
        cache_write_tokens: u["cache_creation_input_tokens"].as_u64().unwrap_or(0),
    };
    Ok(ModelResponse {
        content,
        stop_reason,
        usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_roundtrip() {
        let msgs = vec![
            Message::user_text("hi"),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "t1".into(),
                    name: "Read".into(),
                    input: json!({"file_path":"a"}),
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "t1".into(),
                    content: "boom".into(),
                    is_error: true,
                    images: vec![ImageData {
                        media_type: "image/png".into(),
                        data: "AAA".into(),
                    }],
                }],
            },
        ];
        let w = to_wire(&msgs);
        assert_eq!(w[1]["content"][0]["type"], "tool_use");
        assert_eq!(w[2]["content"][0]["tool_use_id"], "t1");
        assert_eq!(w[2]["content"][0]["is_error"], true);
        assert_eq!(
            w[2]["content"][0]["content"][1]["source"]["media_type"],
            "image/png"
        );

        let resp = json!({"content":[{"type":"text","text":"ok"},{"type":"tool_use","id":"x","name":"Bash","input":{"command":"ls"}}],
            "stop_reason":"tool_use","usage":{"input_tokens":10,"cache_read_input_tokens":90,"output_tokens":5}});
        let r = parse_response(&resp).unwrap();
        assert_eq!(r.stop_reason, StopReason::ToolUse);
        assert_eq!(r.usage.input_tokens, 100);
        assert_eq!(r.usage.cache_read_tokens, 90);
        assert!(matches!(&r.content[1], ContentBlock::ToolUse { name, .. } if name == "Bash"));
    }
}
