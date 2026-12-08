//! Anthropic Messages API adapter.

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

use super::{http_client, post_json_with_retry, sse, Provider, StreamDelta};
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

impl AnthropicProvider {
    fn body(&self, req: &CompletionRequest) -> Value {
        let mut tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({"name":t.name,"description":t.description,"input_schema":t.input_schema}))
            .collect();
        // Prompt caching: tools, system and the conversation so far form a stable prefix.
        // Breakpoints on the last tool, the system prompt and the last message (max 4 allowed).
        if let Some(t) = tools.last_mut() {
            t["cache_control"] = json!({"type":"ephemeral"});
        }
        let mut messages = to_wire(&req.messages);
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
        body
    }

    fn url(&self) -> String {
        let base = self
            .cfg
            .base_url
            .clone()
            .unwrap_or_else(|| "https://api.anthropic.com".into());
        format!("{}/v1/messages", base.trim_end_matches('/'))
    }

    fn request(&self, url: &str) -> reqwest::RequestBuilder {
        let mut rb = self
            .http
            .post(url)
            .header("anthropic-version", "2023-06-01");
        if let Some(k) = &self.key {
            rb = rb.header("x-api-key", k);
        }
        for (h, val) in &self.cfg.extra_headers {
            rb = rb.header(h, val);
        }
        rb
    }

    async fn stream_once(
        &self,
        url: &str,
        body: &Value,
        on: &(dyn Fn(StreamDelta) + Send + Sync),
    ) -> Result<ModelResponse> {
        let resp = sse::post_with_retry(|| self.request(url), body).await?;
        if !sse::is_event_stream(&resp) {
            let v: Value = resp.json().await?;
            let r = parse_response(&v)?;
            let t = r.text();
            if !t.is_empty() {
                on(StreamDelta::Text(t));
            }
            return Ok(r);
        }
        let mut rd = sse::SseReader::new(resp);
        let mut acc = StreamAcc::default();
        while let Some(f) = rd.next().await? {
            if f.data.is_empty() || f.data == "[DONE]" {
                continue;
            }
            let v: Value = serde_json::from_str(&f.data)
                .map_err(|e| anyhow!("bad stream data ({e}): {}", super::truncate(&f.data, 200)))?;
            if let Some(t) = acc.apply(&v)? {
                on(StreamDelta::Text(t));
            }
            if acc.finished {
                break;
            }
        }
        if !acc.finished {
            return Err(anyhow!("stream interrupted: ended before message_stop"));
        }
        parse_response(&acc.into_value())
    }
}

/// Builds a whole Messages response from stream events.
#[derive(Default)]
pub struct StreamAcc {
    blocks: Vec<Value>,
    partial_json: Vec<String>,
    stop_reason: Value,
    usage: Value,
    pub finished: bool,
}

impl StreamAcc {
    /// Apply one event; returns new text to show, if any.
    pub fn apply(&mut self, v: &Value) -> Result<Option<String>> {
        match v["type"].as_str().unwrap_or("") {
            "message_start" => {
                self.usage = v["message"]["usage"].clone();
            }
            "content_block_start" => {
                let i = v["index"].as_u64().unwrap_or(self.blocks.len() as u64) as usize;
                while self.blocks.len() <= i {
                    self.blocks.push(json!({"type":"other"}));
                    self.partial_json.push(String::new());
                }
                self.blocks[i] = v["content_block"].clone();
                if self.blocks[i]["type"] == "text" && self.blocks[i]["text"].is_null() {
                    self.blocks[i]["text"] = json!("");
                }
            }
            "content_block_delta" => {
                let i = v["index"].as_u64().unwrap_or(0) as usize;
                if i >= self.blocks.len() {
                    return Ok(None);
                }
                let d = &v["delta"];
                match d["type"].as_str() {
                    Some("text_delta") => {
                        let t = d["text"].as_str().unwrap_or("");
                        let cur = self.blocks[i]["text"].as_str().unwrap_or("").to_string();
                        self.blocks[i]["text"] = json!(cur + t);
                        if !t.is_empty() {
                            return Ok(Some(t.to_string()));
                        }
                    }
                    Some("input_json_delta") => {
                        self.partial_json[i].push_str(d["partial_json"].as_str().unwrap_or(""));
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let i = v["index"].as_u64().unwrap_or(0) as usize;
                if i < self.blocks.len() && self.blocks[i]["type"] == "tool_use" {
                    let raw = self.partial_json[i].trim();
                    self.blocks[i]["input"] = if raw.is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str(raw).unwrap_or_else(|_| json!({"_raw_arguments": raw}))
                    };
                }
            }
            "message_delta" => {
                if !v["delta"]["stop_reason"].is_null() {
                    self.stop_reason = v["delta"]["stop_reason"].clone();
                }
                if let Some(o) = v["usage"].as_object() {
                    for (k, val) in o {
                        if !val.is_null() {
                            self.usage[k] = val.clone();
                        }
                    }
                }
            }
            "message_stop" => self.finished = true,
            "error" => {
                return Err(anyhow!(
                    "model API error ({}): {}",
                    v["error"]["type"].as_str().unwrap_or("error"),
                    v["error"]["message"].as_str().unwrap_or("")
                ))
            }
            _ => {}
        }
        Ok(None)
    }

    pub fn into_value(self) -> Value {
        json!({"content": self.blocks, "stop_reason": self.stop_reason, "usage": self.usage})
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        &self.name
    }

    async fn complete(&self, req: &CompletionRequest) -> Result<ModelResponse> {
        let url = self.url();
        let body = self.body(req);
        let v = post_json_with_retry(|| self.request(&url), &body).await?;
        parse_response(&v)
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        on: &(dyn Fn(StreamDelta) + Send + Sync),
    ) -> Result<ModelResponse> {
        let url = self.url();
        let mut body = self.body(req);
        body["stream"] = json!(true);
        let mut attempt = 0;
        loop {
            match self.stream_once(&url, &body, on).await {
                Ok(r) => return Ok(r),
                Err(e) if attempt < 2 && super::retryable_stream_error(&e) => {
                    attempt += 1;
                    on(StreamDelta::Reset);
                    tokio::time::sleep(std::time::Duration::from_millis(1000 * attempt)).await;
                }
                Err(e) => return Err(e),
            }
        }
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

    #[test]
    fn stream_accumulates_text_and_tool_calls() {
        let evs = [
            json!({"type":"message_start","message":{"usage":{"input_tokens":12,"cache_read_input_tokens":100,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tu1","name":"Read","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"file_pa"}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"th\":\"a.rs\"}"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":30}}),
            json!({"type":"message_stop"}),
        ];
        let mut acc = StreamAcc::default();
        let mut shown = String::new();
        for e in &evs {
            if let Some(t) = acc.apply(e).unwrap() {
                shown += &t;
            }
        }
        assert!(acc.finished);
        assert_eq!(shown, "Hello");
        let r = parse_response(&acc.into_value()).unwrap();
        assert_eq!(r.text(), "Hello");
        assert_eq!(r.stop_reason, StopReason::ToolUse);
        assert!(
            matches!(&r.content[1], ContentBlock::ToolUse { input, .. } if input["file_path"] == "a.rs")
        );
        assert_eq!(r.usage.output_tokens, 30);
        assert_eq!(r.usage.input_tokens, 112);
        assert!(StreamAcc::default()
            .apply(&json!({"type":"error","error":{"type":"overloaded_error","message":"busy"}}))
            .is_err());
    }
}
