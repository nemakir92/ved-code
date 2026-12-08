//! OpenAI Chat Completions adapter. Also serves every OpenAI-compatible server:
//! Ollama, LM Studio, vLLM, llama.cpp server, OpenRouter, Together, Groq, Azure-compatible gateways...

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

use super::{http_client, post_json_with_retry, sse, Provider, StreamDelta};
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

/// `send_reasoning`: echo the model's own earlier reasoning back as `reasoning_content` on
/// assistant messages that called tools (needed by some reasoning servers, see ProviderConfig).
pub fn to_wire(system: &str, messages: &[Message], send_reasoning: bool) -> Vec<Value> {
    let mut out = vec![json!({"role":"system","content":system})];
    for m in messages {
        match m.role {
            Role::Assistant => {
                let text = m.text();
                let reasoning: String = m
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Thinking {
                            text,
                            signature: None,
                            redacted: None,
                        } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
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
                    if send_reasoning && !reasoning.is_empty() {
                        msg["reasoning_content"] = json!(reasoning);
                    }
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
                        ContentBlock::ToolUse { .. } | ContentBlock::Thinking { .. } => {}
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

impl OpenAiProvider {
    fn body(&self, req: &CompletionRequest) -> Value {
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
        let mut body = json!({ "model": req.model, "messages": to_wire(&req.system, &req.messages, self.cfg.send_reasoning) });
        body[field] = json!(req.max_tokens);
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools);
        }
        // OpenAI caches long prompt prefixes automatically; a stable key per conversation keeps
        // requests that share a prefix on the same cache.
        if let Some(k) = &req.cache_key {
            if self.is_openai() {
                body["prompt_cache_key"] = json!(k);
            }
        }
        if let Some(r) = &req.reasoning {
            crate::reasoning::apply_openai(&mut body, r, self.is_openrouter());
        }
        body
    }

    fn is_openrouter(&self) -> bool {
        self.cfg
            .base_url
            .as_deref()
            .map(|u| u.contains("openrouter.ai"))
            .unwrap_or(false)
    }

    fn is_openai(&self) -> bool {
        self.cfg
            .base_url
            .as_deref()
            .map(|u| u.contains("api.openai.com"))
            .unwrap_or(true)
    }

    fn url(&self) -> String {
        let base = self
            .cfg
            .base_url
            .clone()
            .unwrap_or_else(|| "https://api.openai.com/v1".into());
        format!("{}/chat/completions", base.trim_end_matches('/'))
    }

    fn request(&self, url: &str) -> reqwest::RequestBuilder {
        let mut rb = self.http.post(url);
        if let Some(k) = &self.key {
            rb = rb.bearer_auth(k);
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
        let mut done = false;
        while let Some(f) = rd.next().await? {
            if f.data.is_empty() {
                continue;
            }
            if f.data.trim() == "[DONE]" {
                done = true;
                break;
            }
            let v: Value = serde_json::from_str(&f.data)
                .map_err(|e| anyhow!("bad stream data ({e}): {}", super::truncate(&f.data, 200)))?;
            if let Some(d) = acc.apply(&v)? {
                on(d);
            }
        }
        if !done && acc.finish.is_null() {
            return Err(anyhow!(
                "stream interrupted: ended before the reply finished"
            ));
        }
        parse_response(&acc.into_value())
    }
}

/// Builds a whole Chat Completions response from streamed chunks.
#[derive(Default)]
pub struct StreamAcc {
    text: String,
    reasoning: String,
    calls: Vec<Value>,
    finish: Value,
    usage: Value,
}

impl StreamAcc {
    pub fn apply(&mut self, v: &Value) -> Result<Option<StreamDelta>> {
        if let Some(err) = v.get("error") {
            return Err(anyhow!(
                "model API error: {}",
                err["message"].as_str().unwrap_or(&err.to_string())
            ));
        }
        if v["usage"].is_object() {
            self.usage = v["usage"].clone();
        }
        let Some(ch) = v["choices"].get(0) else {
            return Ok(None);
        };
        if !ch["finish_reason"].is_null() {
            self.finish = ch["finish_reason"].clone();
        }
        let d = &ch["delta"];
        if let Some(calls) = d["tool_calls"].as_array() {
            for c in calls {
                let i = c["index"].as_u64().unwrap_or(self.calls.len() as u64) as usize;
                while self.calls.len() <= i {
                    self.calls
                        .push(json!({"id": null, "type":"function", "function": {"name": "", "arguments": ""}}));
                }
                let slot = &mut self.calls[i];
                if let Some(id) = c["id"].as_str() {
                    slot["id"] = json!(id);
                }
                if let Some(n) = c["function"]["name"].as_str() {
                    let cur = slot["function"]["name"].as_str().unwrap_or("").to_string();
                    slot["function"]["name"] = json!(cur + n);
                }
                if let Some(a) = c["function"]["arguments"].as_str() {
                    let cur = slot["function"]["arguments"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    slot["function"]["arguments"] = json!(cur + a);
                }
            }
        }
        // Reasoning text: `reasoning_content` (DeepSeek, vLLM, LM Studio) or `reasoning`
        // (OpenRouter, Ollama, Groq).
        if let Some(r) = reasoning_field(d) {
            if !r.is_empty() {
                self.reasoning.push_str(r);
                return Ok(Some(StreamDelta::Thinking(r.to_string())));
            }
        }
        match d["content"].as_str() {
            Some(t) if !t.is_empty() => {
                self.text.push_str(t);
                Ok(Some(StreamDelta::Text(t.to_string())))
            }
            _ => Ok(None),
        }
    }

    pub fn into_value(self) -> Value {
        let mut msg = json!({"role":"assistant","content": self.text});
        if !self.reasoning.is_empty() {
            msg["reasoning_content"] = json!(self.reasoning);
        }
        if !self.calls.is_empty() {
            msg["tool_calls"] = Value::Array(self.calls);
        }
        json!({"choices":[{"message": msg, "finish_reason": self.finish}], "usage": self.usage})
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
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
        body["stream_options"] = json!({"include_usage": true});
        let mut attempt = 0;
        loop {
            match self.stream_once(&url, &body, on).await {
                Ok(r) => return Ok(r),
                // Some compatible servers reject stream_options; drop it and try again.
                Err(e)
                    if body.get("stream_options").is_some()
                        && format!("{e}").contains("stream_options") =>
                {
                    body.as_object_mut().map(|o| o.remove("stream_options"));
                }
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

fn reasoning_field(v: &Value) -> Option<&str> {
    v["reasoning_content"]
        .as_str()
        .or_else(|| v["reasoning"].as_str())
}

pub fn parse_response(v: &Value) -> Result<ModelResponse> {
    let choice = v["choices"]
        .get(0)
        .ok_or_else(|| anyhow!("unexpected OpenAI response: {v}"))?;
    let msg = &choice["message"];
    let mut content = vec![];
    if let Some(r) = reasoning_field(msg) {
        if !r.trim().is_empty() {
            content.push(ContentBlock::Thinking {
                text: r.to_string(),
                signature: None,
                redacted: None,
            });
        }
    }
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
        reasoning_tokens: v["usage"]["completion_tokens_details"]["reasoning_tokens"]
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
    fn stream_accumulates_text_tool_calls_and_usage() {
        let chunks = [
            json!({"choices":[{"delta":{"role":"assistant","content":"Hi "}}]}),
            json!({"choices":[{"delta":{"content":"there"}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"Bash","arguments":"{\"comm"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"and\":\"ls\"}"}}]}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":50,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":40}}}),
        ];
        let mut acc = StreamAcc::default();
        let mut shown = String::new();
        for c in &chunks {
            if let Some(StreamDelta::Text(t)) = acc.apply(c).unwrap() {
                shown += &t;
            }
        }
        assert_eq!(shown, "Hi there");
        let r = parse_response(&acc.into_value()).unwrap();
        assert_eq!(r.stop_reason, StopReason::ToolUse);
        assert!(
            matches!(&r.content[1], ContentBlock::ToolUse { id, input, .. } if id == "c1" && input["command"] == "ls")
        );
        assert_eq!(r.usage.cache_read_tokens, 40);
        assert_eq!(r.usage.output_tokens, 7);
    }

    #[test]
    fn reasoning_text_usage_and_passback() {
        let chunks = [
            json!({"choices":[{"delta":{"reasoning_content":"First, "}}]}),
            json!({"choices":[{"delta":{"reasoning":"look."}}]}),
            json!({"choices":[{"delta":{"content":"Done"}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":9,"completion_tokens_details":{"reasoning_tokens":6}}}),
        ];
        let mut acc = StreamAcc::default();
        let mut thought = String::new();
        for c in &chunks {
            if let Some(StreamDelta::Thinking(t)) = acc.apply(c).unwrap() {
                thought += &t;
            }
        }
        assert_eq!(thought, "First, look.");
        let r = parse_response(&acc.into_value()).unwrap();
        assert_eq!(r.thinking(), "First, look.");
        assert_eq!(r.text(), "Done");
        assert_eq!(r.usage.reasoning_tokens, 6);

        let msgs = vec![Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    text: "plan".into(),
                    signature: None,
                    redacted: None,
                },
                ContentBlock::Thinking {
                    text: "claude-only".into(),
                    signature: Some("S".into()),
                    redacted: None,
                },
                ContentBlock::ToolUse {
                    id: "c".into(),
                    name: "Read".into(),
                    input: json!({}),
                },
            ],
        }];
        assert!(to_wire("s", &msgs, false)[1]
            .get("reasoning_content")
            .is_none());
        assert_eq!(to_wire("s", &msgs, true)[1]["reasoning_content"], "plan");
    }
}
