//! OpenAI Chat Completions adapter. Also serves every OpenAI-compatible server:
//! Ollama, LM Studio, vLLM, llama.cpp server, OpenRouter, Together, Groq, Azure-compatible gateways...

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

use super::{http_client, post_json_with_retry, Provider};
use crate::config::ProviderConfig;
use crate::types::*;

pub struct OpenAiProvider {
    name: String,
    cfg: ProviderConfig,
    key: Option<String>,
    http: reqwest::Client,
}

impl OpenAiProvider {
    pub fn new(name: String, cfg: ProviderConfig, key: Option<String>) -> Result<Self> {
        Ok(Self {
            name,
            cfg,
            key,
            http: http_client()?,
        })
    }
}

fn data_url(i: &ImageData) -> Value {
    json!({"type":"image_url","image_url":{"url":format!("data:{};base64,{}", i.media_type, i.data)}})
}

pub fn to_wire(system: &str, messages: &[Message]) -> Vec<Value> {
    let mut out = vec![json!({"role":"system","content":system})];
    for m in messages {
        match m.role {
            Role::Assistant => {
                let text = m.text();
                let calls: Vec<Value> = m
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::ToolUse { id, name, input } => Some(json!({
                            "id": id, "type": "function",
                            "function": {"name": name, "arguments": input.to_string()}
                        })),
                        _ => None,
                    })
                    .collect();
                let mut msg = json!({"role":"assistant","content": if text.is_empty() { Value::Null } else { Value::String(text) }});
                if !calls.is_empty() {
                    msg["tool_calls"] = Value::Array(calls);
                }
                out.push(msg);
            }
            Role::User => {
                // Tool results become role=tool messages; images in tool results are re-attached
                // in a follow-up user message because tool messages are text-only in this API.
                let mut parts = vec![];
                let mut deferred_images = vec![];
                for b in &m.content {
                    match b {
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            images,
                        } => {
                            let c = if *is_error {
                                format!("ERROR: {content}")
                            } else {
                                content.clone()
                            };
                            out.push(json!({"role":"tool","tool_call_id":tool_use_id,"content":c}));
                            deferred_images.extend(images.iter().map(data_url));
                        }
                        ContentBlock::Text { text } => {
                            parts.push(json!({"type":"text","text":text}))
                        }
                        ContentBlock::Image { image } => parts.push(data_url(image)),
                        ContentBlock::ToolUse { .. } => {}
                    }
                }
                if !deferred_images.is_empty() {
                    let mut p = vec![
                        json!({"type":"text","text":"(images returned by the tool call above)"}),
                    ];
                    p.extend(deferred_images);
                    out.push(json!({"role":"user","content":p}));
                }
                if !parts.is_empty() {
                    let only_text = parts.iter().all(|p| p["type"] == "text");
                    if only_text {
                        let t: Vec<&str> =
                            parts.iter().filter_map(|p| p["text"].as_str()).collect();
                        out.push(json!({"role":"user","content":t.join("\n")}));
                    } else {
                        out.push(json!({"role":"user","content":parts}));
                    }
                }
            }
        }
    }
    out
}

#[async_trait]
impl Provider for OpenAiProvider {
    fn name(&self) -> &str {
        &self.name
    }

    async fn complete(&self, req: &CompletionRequest) -> Result<ModelResponse> {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({"type":"function","function":{"name":t.name,"description":t.description,"parameters":t.input_schema}}))
            .collect();
        let field = self
            .cfg
            .max_tokens_field
            .clone()
            .unwrap_or_else(|| "max_tokens".into());
        let mut body =
            json!({ "model": req.model, "messages": to_wire(&req.system, &req.messages) });
        body[field] = json!(req.max_tokens);
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools);
        }
        let base = self
            .cfg
            .base_url
            .clone()
            .unwrap_or_else(|| "https://api.openai.com/v1".into());
        let url = format!("{}/chat/completions", base.trim_end_matches('/'));
        let v = post_json_with_retry(
            || {
                let mut rb = self.http.post(&url);
                if let Some(k) = &self.key {
                    rb = rb.bearer_auth(k);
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
    let choice = v["choices"]
        .get(0)
        .ok_or_else(|| anyhow!("unexpected OpenAI response: {v}"))?;
    let msg = &choice["message"];
    let mut content = vec![];
    if let Some(t) = msg["content"].as_str() {
        if !t.is_empty() {
            content.push(ContentBlock::Text { text: t.into() });
        }
    }
    if let Some(calls) = msg["tool_calls"].as_array() {
        for (i, c) in calls.iter().enumerate() {
            let args = c["function"]["arguments"].as_str().unwrap_or("{}");
            let input: Value =
                serde_json::from_str(args).unwrap_or_else(|_| json!({"_raw_arguments": args}));
            let id = c["id"]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| format!("call_{i}_{}", uuid::Uuid::new_v4().simple()));
            content.push(ContentBlock::ToolUse {
                id,
                name: c["function"]["name"].as_str().unwrap_or("").into(),
                input,
            });
        }
    }
    let has_calls = content
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
    let stop_reason = match choice["finish_reason"].as_str() {
        _ if has_calls => StopReason::ToolUse,
        Some("stop") => StopReason::EndTurn,
        Some("length") => StopReason::MaxTokens,
        _ => StopReason::EndTurn,
    };
    let usage = Usage {
        input_tokens: v["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
        output_tokens: v["usage"]["completion_tokens"].as_u64().unwrap_or(0),
        cache_read_tokens: v["usage"]["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(0),
        cache_write_tokens: 0,
    };
    Ok(ModelResponse {
        content,
        stop_reason,
        usage,
    })
}
