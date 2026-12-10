//! Context compaction: first elide bulky old tool output, then summarise the older part of the
//! conversation with the model, keeping recent turns verbatim. Tool-use/result pairs are never split.

use anyhow::Result;

use crate::providers::Provider;
use crate::types::*;

pub fn total_tokens(msgs: &[Message]) -> usize {
    msgs.iter().map(|m| m.approx_tokens()).sum()
}

pub fn elide_old_outputs(msgs: &mut [Message], keep_last: usize) {
    let n = msgs.len();
    for m in msgs.iter_mut().take(n.saturating_sub(keep_last)) {
        // Reasoning from finished earlier turns may be dropped (providers ignore or strip it);
        // keep a block if it is all the message has.
        if m.content.iter().any(|b| !b.is_thinking()) {
            m.content.retain(|b| !b.is_thinking());
        }
        for b in m.content.iter_mut() {
            match b {
                ContentBlock::ToolResult {
                    content, images, ..
                } => {
                    images.clear();
                    if content.len() > 1500 {
                        let head = &content[..content.floor_char_boundary(600)];
                        *content =
                            format!("{head}\n[... older tool output elided during compaction ...]");
                    }
                }
                ContentBlock::Image { .. } => {
                    *b = ContentBlock::Text {
                        text: "[image elided during compaction]".into(),
                    }
                }
                _ => {}
            }
        }
    }
}

fn render(msgs: &[Message]) -> String {
    let mut out = String::new();
    for m in msgs {
        for b in &m.content {
            match b {
                ContentBlock::Text { text } => out.push_str(&format!(
                    "{}: {}\n",
                    if m.role == Role::User {
                        "USER"
                    } else {
                        "ASSISTANT"
                    },
                    text
                )),
                ContentBlock::ToolUse { name, input, .. } => {
                    let s = input.to_string();
                    out.push_str(&format!(
                        "ASSISTANT called {name}: {}\n",
                        &s[..s.floor_char_boundary(400)]
                    ))
                }
                ContentBlock::ToolResult {
                    content, is_error, ..
                } => out.push_str(&format!(
                    "TOOL {}: {}\n",
                    if *is_error { "ERROR" } else { "result" },
                    &content[..content.floor_char_boundary(800)]
                )),
                ContentBlock::Image { .. } => out.push_str("[image]\n"),
                // Reasoning is not part of what was said or done.
                ContentBlock::Thinking { .. } => {}
            }
        }
    }
    out
}

const SUMMARY_SYSTEM: &str = "You are summarizing an in-progress software engineering session so the agent can continue seamlessly with less context. \
Write a dense summary with these sections: 1) User's goals and explicit instructions/preferences (verbatim where important) \
2) Key decisions and findings 3) Files read/changed and what changed 4) Commands run and their outcomes (esp. failing tests/errors) \
5) Current state and the exact next steps. Do not invent anything.";

/// Returns the compacted conversation.
pub async fn compact(
    provider: &dyn Provider,
    model: &str,
    msgs: &[Message],
    keep_recent_tokens: usize,
    focus: Option<&str>,
) -> Result<Vec<Message>> {
    let mut out = msgs.to_vec();
    elide_old_outputs(&mut out, 6);
    if focus.is_none() && total_tokens(&out) <= keep_recent_tokens * 2 {
        return Ok(out);
    }
    // Candidate split points: plain user prompts (no tool results), so pairs are never split.
    let clean: Vec<usize> = out
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == Role::User && !m.has_tool_result())
        .map(|(i, _)| i)
        .collect();
    let mut split = None;
    for &i in &clean {
        if i > 0 && total_tokens(&out[i..]) <= keep_recent_tokens {
            split = Some(i);
            break;
        }
    }
    let split = match split.or_else(|| clean.iter().copied().rfind(|i| *i > 0)) {
        Some(s) => s,
        None => return Ok(out), // single long turn: elision is all we can do safely
    };
    let mut prompt = format!("<transcript>\n{}\n</transcript>", render(&out[..split]));
    if let Some(f) = focus {
        prompt.push_str(&format!("\n\nPay special attention to: {f}"));
    }
    let req = CompletionRequest {
        model: model.into(),
        system: SUMMARY_SYSTEM.into(),
        messages: vec![Message::user_text(prompt)],
        tools: vec![],
        max_tokens: 4000,
        cache_key: None,
        // Summaries use the provider's defaults.
        reasoning: None,
    };
    let summary = provider
        .complete(&req)
        .await?
        .content
        .iter()
        .filter_map(|b| {
            if let ContentBlock::Text { text } = b {
                Some(text.clone())
            } else {
                None
            }
        })
        .collect::<String>();
    let mut rest = out[split..].to_vec();
    rest[0].content.insert(
        0,
        ContentBlock::Text { text: format!("<conversation_summary>\nThe earlier part of this session was compacted:\n{summary}\n</conversation_summary>\n\n") },
    );
    Ok(rest)
}
