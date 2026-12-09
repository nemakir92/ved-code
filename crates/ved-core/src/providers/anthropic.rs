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
            let mut content: Vec<Value> = m
                .content
                .iter()
                .filter_map(|b| Some(match b {
                    ContentBlock::Text { text } => json!({"type":"text","text":text}),
                    ContentBlock::Image { image } => image_json(image),
                    ContentBlock::ToolUse { id, name, input } => json!({"type":"tool_use","id":id,"name":name,"input":input}),
                    ContentBlock::ToolResult { tool_use_id, content, is_error, images } => {
                        let mut parts = vec![json!({"type":"text","text": if content.is_empty() { "(no output)" } else { content }})];
                        parts.extend(images.iter().map(image_json));
                        json!({"type":"tool_result","tool_use_id":tool_use_id,"content":parts,"is_error":is_error})
                    }
                    // Claude's own thinking goes back unchanged (the signature verifies it).
                    // Reasoning from other providers has no signature and is not sent.
                    ContentBlock::Thinking { redacted: Some(data), .. } => {
                        json!({"type":"redacted_thinking","data":data})
                    }
                    ContentBlock::Thinking { text, signature: Some(sig), .. } => {
                        json!({"type":"thinking","thinking":text,"signature":sig})
                    }
                    ContentBlock::Thinking { .. } => return None,
                }))
                .collect();
            if content.is_empty() {
                content.push(json!({"type":"text","text":"(no content)"}));
            }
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
        // Thinking blocks can't carry a cache breakpoint: use the last other block.
        if let Some(last) = messages
            .last_mut()
            .and_then(|m| m["content"].as_array_mut())
            .and_then(|c| {
                c.iter_mut()
                    .rev()
                    .find(|b| b["type"] != "thinking" && b["type"] != "redacted_thinking")
            })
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
        if let Some(r) = &req.reasoning {
            crate::reasoning::apply_anthropic(&mut body, &req.model, r);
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
            let th = r.thinking();
            if !th.is_empty() {
                on(StreamDelta::Thinking(th));
            }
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
            if let Some(d) = acc.apply(&v)? {
                on(d);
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
    /// Apply one event; returns new text or thinking to show, if any.
    pub fn apply(&mut self, v: &Value) -> Result<Option<StreamDelta>> {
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
                if self.blocks[i]["type"] == "thinking" && self.blocks[i]["thinking"].is_null() {
                    self.blocks[i]["thinking"] = json!("");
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
                            return Ok(Some(StreamDelta::Text(t.to_string())));
                        }
                    }
                    Some("thinking_delta") => {
                        let t = d["thinking"].as_str().unwrap_or("");
                        let cur = self.blocks[i]["thinking"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        self.blocks[i]["thinking"] = json!(cur + t);
                        if !t.is_empty() {
                            return Ok(Some(StreamDelta::Thinking(t.to_string())));
                        }
                    }
                    Some("signature_delta") => {
                        let s = d["signature"].as_str().unwrap_or("");
                        let cur = self.blocks[i]["signature"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        self.blocks[i]["signature"] = json!(cur + s);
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
            Some("thinking") => content.push(ContentBlock::Thinking {
                text: b["thinking"].as_str().unwrap_or("").into(),
                signature: b["signature"].as_str().map(String::from),
                redacted: None,
            }),
            Some("redacted_thinking") => content.push(ContentBlock::Thinking {
                text: String::new(),
                signature: None,
                redacted: b["data"].as_str().map(String::from),
            }),
            _ => {} // server-tool blocks are not used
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
        reasoning_tokens: u["output_tokens_details"]["thinking_tokens"]
            .as_u64()
            .unwrap_or(0),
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
            if let Some(StreamDelta::Text(t)) = acc.apply(e).unwrap() {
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

    #[test]
    fn thinking_streams_round_trips_and_skips_foreign_reasoning() {
        let evs = [
            json!({"type":"message_start","message":{"usage":{"input_tokens":5,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me "}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"check."}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"SIG123"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"ENC"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"t1","name":"Read","input":{}}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":40,"output_tokens_details":{"thinking_tokens":30}}}),
            json!({"type":"message_stop"}),
        ];
        let mut acc = StreamAcc::default();
        let mut thought = String::new();
        for e in &evs {
            if let Some(StreamDelta::Thinking(t)) = acc.apply(e).unwrap() {
                thought += &t;
            }
        }
        assert_eq!(thought, "Let me check.");
        let r = parse_response(&acc.into_value()).unwrap();
        assert_eq!(r.thinking(), "Let me check.");
        assert_eq!(r.usage.reasoning_tokens, 30);
        assert!(
            matches!(&r.content[0], ContentBlock::Thinking { signature: Some(s), .. } if s == "SIG123")
        );
        assert!(
            matches!(&r.content[1], ContentBlock::Thinking { redacted: Some(d), .. } if d == "ENC")
        );

        // Sent back unchanged, in order, before the tool call; reasoning without a signature
        // (from another provider) is dropped.
        let mut msgs = vec![
            Message::user_text("hi"),
            Message {
                role: Role::Assistant,
                content: r.content.clone(),
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Thinking {
                    text: "foreign".into(),
                    signature: None,
                    redacted: None,
                }],
            },
        ];
        let w = to_wire(&msgs);
        assert_eq!(
            w[1]["content"][0],
            json!({"type":"thinking","thinking":"Let me check.","signature":"SIG123"})
        );
        assert_eq!(
            w[1]["content"][1],
            json!({"type":"redacted_thinking","data":"ENC"})
        );
        assert_eq!(w[1]["content"][2]["type"], "tool_use");
        assert_eq!(w[2]["content"][0]["type"], "text");

        // The cache breakpoint never lands on a thinking block.
        msgs.truncate(2);
        let p = AnthropicProvider::new(
            "a".into(),
            crate::config::Settings::default().providers["anthropic"].clone(),
            None,
        )
        .unwrap();
        let req = CompletionRequest {
            model: "claude-opus-5-5".into(),
            system: "s".into(),
            messages: msgs,
            tools: vec![],
            max_tokens: 1000,
            cache_key: None,
            reasoning: Some(crate::reasoning::Reasoning {
                effort: Some(crate::reasoning::Effort::Low),
                show: true,
                ..Default::default()
            }),
        };
        let b = p.body(&req);
        let last = &b["messages"][1]["content"];
        assert!(last[2].get("cache_control").is_some());
        assert!(last[0].get("cache_control").is_none());
        assert_eq!(b["output_config"]["effort"], "low");
        assert_eq!(b["thinking"]["display"], "summarized");
    }
}
