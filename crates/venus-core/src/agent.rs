//! The agent loop: model call → tool calls (permission-checked, hooked, sandboxed, redacted) →
//! results → repeat, with compaction, self-correction nudges, Stop-hook continuation and interrupts.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

use crate::compaction;
use crate::hooks::{HookOutcome, Hooks};
use crate::prompt::PLAN_MODE;
use crate::providers::Provider;
use crate::security::permissions::{Decision, PermissionEngine, PermissionMode};
use crate::security::secrets::redact;
use crate::session::SessionStore;
use crate::tools::{Approval, Tool, ToolCtx, ToolOutput};
use crate::types::*;

pub struct Agent {
    pub name: String,
    pub provider: Arc<dyn Provider>,
    pub provider_spec: String,
    pub model: String,
    pub small_model: Option<(Arc<dyn Provider>, String)>,
    pub tools: Vec<Arc<dyn Tool>>,
    pub ctx: ToolCtx,
    pub hooks: Arc<Hooks>,
    pub system_prompt: String,
    pub messages: Vec<Message>,
    pub session: Option<Arc<SessionStore>>,
    pub usage: Usage,
    pub max_turns: usize,
    failure_counts: HashMap<String, usize>,
}

impl Agent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: String,
        provider: Arc<dyn Provider>,
        provider_spec: String,
        model: String,
        tools: Vec<Arc<dyn Tool>>,
        ctx: ToolCtx,
        hooks: Arc<Hooks>,
        system_prompt: String,
        session: Option<Arc<SessionStore>>,
        max_turns: usize,
    ) -> Self {
        Self {
            name,
            provider,
            provider_spec,
            model,
            small_model: None,
            tools,
            ctx,
            hooks,
            system_prompt,
            messages: vec![],
            session,
            usage: Usage::default(),
            max_turns,
            failure_counts: HashMap::new(),
        }
    }

    pub fn perms(&self) -> &Arc<PermissionEngine> {
        &self.ctx.perms
    }

    fn emit(&self, e: AgentEvent) {
        (self.ctx.events)(e);
    }

    fn persist(&self, m: &Message) {
        if let Some(s) = &self.session {
            let _ = s.append(m);
        }
    }

    pub fn replace_history(&mut self, msgs: Vec<Message>) {
        self.messages = msgs;
        if let Some(s) = &self.session {
            let _ = s.reset(&self.messages);
        }
    }

    fn push(&mut self, m: Message) {
        // Merge consecutive user messages (e.g. after an interrupted model call).
        if m.role == Role::User {
            if let Some(last) = self.messages.last_mut() {
                if last.role == Role::User {
                    last.content.extend(m.content.clone());
                    if let Some(s) = &self.session {
                        let _ = s.reset(&self.messages);
                    }
                    return;
                }
            }
        }
        self.persist(&m);
        self.messages.push(m);
    }

    fn tool_specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|t| t.spec()).collect()
    }

    fn system(&self) -> String {
        if self.ctx.perms.mode() == PermissionMode::Plan {
            format!("{}{}", self.system_prompt, PLAN_MODE)
        } else {
            self.system_prompt.clone()
        }
    }

    /// Manually or automatically compact the conversation.
    pub async fn compact(&mut self, focus: Option<&str>) -> Result<()> {
        let before = compaction::total_tokens(&self.messages);
        let _ = self
            .hooks
            .run("PreCompact", None, json!({"tokens": before}))
            .await;
        let (p, m) = match &self.small_model {
            Some((p, m)) => (p.clone(), m.clone()),
            None => (self.provider.clone(), self.model.clone()),
        };
        let keep = (self.ctx.settings.context_window as f32 * 0.15) as usize;
        let new = compaction::compact(p.as_ref(), &m, &self.messages, keep, focus).await?;
        let after = compaction::total_tokens(&new);
        self.replace_history(new);
        self.emit(AgentEvent::Compacted {
            before_tokens: before,
            after_tokens: after,
        });
        Ok(())
    }

    /// Run one user prompt to completion. Returns the final assistant text.
    pub async fn run(&mut self, prompt: Vec<ContentBlock>) -> Result<String> {
        self.ctx.cancel.reset();
        let prompt_text: String = prompt
            .iter()
            .filter_map(|b| {
                if let ContentBlock::Text { text } = b {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect();
        let mut content = prompt;
        match self
            .hooks
            .run("UserPromptSubmit", None, json!({"prompt": prompt_text}))
            .await
        {
            HookOutcome::Block(r) => {
                return Err(anyhow!("prompt blocked by UserPromptSubmit hook: {r}"))
            }
            HookOutcome::Continue { context: Some(c) } => content.push(ContentBlock::Text {
                text: format!("<hook_context>\n{c}\n</hook_context>"),
            }),
            _ => {}
        }
        self.ctx
            .checkpoints
            .begin(&prompt_text, self.messages.len());
        self.push(Message {
            role: Role::User,
            content,
        });

        let mut turns = 0;
        let mut stop_hook_rounds = 0;
        let mut continuation_nudges = 0;
        loop {
            if turns >= self.max_turns {
                let msg = format!(
                    "Stopped after reaching the maximum of {} turns.",
                    self.max_turns
                );
                self.emit(AgentEvent::Notice {
                    message: msg.clone(),
                });
                return Ok(msg);
            }
            turns += 1;

            let limit = (self.ctx.settings.context_window as f32
                * self.ctx.settings.compact_threshold) as usize;
            if compaction::total_tokens(&self.messages) > limit {
                if let Err(e) = self.compact(None).await {
                    self.emit(AgentEvent::Notice {
                        message: format!("auto-compaction failed: {e}"),
                    });
                }
            }

            // Deliver team / user messages that arrived while working (steering).
            if self.ctx.team.is_member(&self.name) {
                let mails = self.ctx.team.take_mail(&self.name);
                if !mails.is_empty() {
                    let content = crate::team::mail_to_content(mails, &self.name);
                    self.push(Message {
                        role: Role::User,
                        content,
                    });
                }
            }
            let req = CompletionRequest {
                model: self.model.clone(),
                system: self.system(),
                messages: self.messages.clone(),
                tools: self.tool_specs(),
                max_tokens: self.ctx.settings.max_output_tokens,
            };
            let resp = tokio::select! {
                r = self.provider.complete(&req) => r?,
                _ = self.ctx.cancel.cancelled() => return Err(anyhow!("interrupted")),
            };
            self.usage += resp.usage;
            self.emit(AgentEvent::Usage {
                agent: self.name.clone(),
                usage: resp.usage,
                model: self.provider_spec.clone(),
            });

            let text: String = resp
                .content
                .iter()
                .filter_map(|b| {
                    if let ContentBlock::Text { text } = b {
                        Some(text.as_str())
                    } else {
                        None
                    }
                })
                .collect();
            if !text.trim().is_empty() {
                self.emit(AgentEvent::AssistantText {
                    agent: self.name.clone(),
                    text: text.clone(),
                });
            }
            let calls: Vec<(String, String, Value)> = resp
                .content
                .iter()
                .filter_map(|b| {
                    if let ContentBlock::ToolUse { id, name, input } = b {
                        Some((id.clone(), name.clone(), input.clone()))
                    } else {
                        None
                    }
                })
                .collect();
            if resp.content.is_empty() {
                self.push(Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "(no response)".into(),
                    }],
                });
            } else {
                self.push(Message {
                    role: Role::Assistant,
                    content: resp.content.clone(),
                });
            }

            if calls.is_empty() {
                if resp.stop_reason == StopReason::MaxTokens && continuation_nudges < 3 {
                    continuation_nudges += 1;
                    self.push(Message::user_text("Your response was cut off by the output limit. Continue exactly where you left off."));
                    continue;
                }
                // Stop hook can deterministically force the agent to keep going (e.g. until tests pass).
                let event = if self.ctx.depth > 0 {
                    "SubagentStop"
                } else {
                    "Stop"
                };
                if stop_hook_rounds < 5 {
                    if let HookOutcome::Block(reason) = self
                        .hooks
                        .run(event, None, json!({"last_message": text}))
                        .await
                    {
                        stop_hook_rounds += 1;
                        self.push(Message::user_text(format!("<stop_hook_feedback>\n{reason}\n</stop_hook_feedback>\nAddress this before finishing.")));
                        continue;
                    }
                }
                self.emit(AgentEvent::Done {
                    agent: self.name.clone(),
                    result: text.clone(),
                    turns,
                });
                return Ok(text);
            }

            let results = self.execute_calls(calls).await;
            self.push(Message {
                role: Role::User,
                content: results,
            });
            if self.ctx.cancel.is_cancelled() {
                return Err(anyhow!("interrupted"));
            }
        }
    }

    async fn execute_calls(&mut self, calls: Vec<(String, String, Value)>) -> Vec<ContentBlock> {
        let all_safe = calls.iter().all(|(_, n, _)| {
            self.tools
                .iter()
                .find(|t| t.name() == *n)
                .map(|t| t.concurrency_safe())
                .unwrap_or(true)
        });
        let outputs: Vec<ToolOutput> = if all_safe && calls.len() > 1 {
            futures::future::join_all(
                calls
                    .iter()
                    .map(|(id, n, i)| self.execute_one(id, n, i.clone())),
            )
            .await
        } else {
            let mut v = vec![];
            for (id, n, i) in &calls {
                if self.ctx.cancel.is_cancelled() {
                    v.push(ToolOutput::err("interrupted by user before running"));
                    continue;
                }
                v.push(self.execute_one(id, n, i.clone()).await);
            }
            v
        };
        let mut blocks = vec![];
        for ((id, name, input), mut out) in calls.into_iter().zip(outputs) {
            // Self-correction: nudge when the same call keeps failing.
            let key = format!("{name}:{input}");
            if out.is_error {
                let c = self.failure_counts.entry(key).or_insert(0);
                *c += 1;
                if *c >= 3 {
                    out.content.push_str("\n\n[This identical call has now failed 3+ times. Stop repeating it: re-read the relevant files, reconsider the root cause, and try a different approach.]");
                }
            } else {
                self.failure_counts.remove(&key);
            }
            blocks.push(ContentBlock::ToolResult {
                tool_use_id: id,
                content: out.content,
                is_error: out.is_error,
                images: out.images,
            });
        }
        blocks
    }

    async fn execute_one(&self, id: &str, name: &str, input: Value) -> ToolOutput {
        let Some(tool) = self.tools.iter().find(|t| t.name() == name).cloned() else {
            return ToolOutput::err(format!(
                "unknown tool '{name}'. Available: {}",
                self.tools
                    .iter()
                    .map(|t| t.name())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        };
        if let Some(raw) = input.get("_raw_arguments") {
            return ToolOutput::err(format!("tool arguments were not valid JSON: {raw}"));
        }
        let ctx = &self.ctx;
        let subject = tool.subject(&input, ctx);
        let mut decision = ctx.perms.evaluate(name, tool.kind(), &subject);

        match self
            .hooks
            .run(
                "PreToolUse",
                Some(name),
                json!({"tool_name": name, "tool_input": input}),
            )
            .await
        {
            HookOutcome::Block(r) => {
                self.emit(AgentEvent::PermissionDenied {
                    agent: self.name.clone(),
                    tool: name.into(),
                    reason: r.clone(),
                });
                return ToolOutput::err(format!("Blocked by PreToolUse hook: {r}"));
            }
            HookOutcome::Allow => {
                if matches!(decision, Decision::Ask(_)) {
                    decision = Decision::Allow;
                }
            }
            _ => {}
        }

        match decision {
            Decision::Deny(r) => {
                self.emit(AgentEvent::PermissionDenied {
                    agent: self.name.clone(),
                    tool: name.into(),
                    reason: r.clone(),
                });
                return ToolOutput::err(format!("Permission denied: {r}"));
            }
            Decision::Ask(reason) => {
                let rule = PermissionEngine::suggest_rule(name, tool.kind(), &subject);
                let preview = tool.preview(&input, ctx);
                match ctx
                    .approver
                    .approve_tool_with_preview(crate::tools::ApprovalRequest {
                        agent: &self.name,
                        tool: name,
                        summary: &tool.summarize(&input),
                        reason: &reason,
                        always_rule: &rule,
                        preview: preview.as_deref(),
                    })
                    .await
                {
                    Approval::Once => {}
                    Approval::Always => ctx.perms.allow_for_session(&rule),
                    Approval::Deny(fb) => {
                        self.emit(AgentEvent::PermissionDenied {
                            agent: self.name.clone(),
                            tool: name.into(),
                            reason: "denied by user".into(),
                        });
                        return ToolOutput::err(match fb {
                        Some(f) if !f.is_empty() => format!("The user denied this tool call and said: {f}"),
                        _ => "The user denied this tool call. Do not retry it; ask how to proceed or take another approach.".into(),
                    });
                    }
                }
            }
            Decision::Allow => {}
        }

        self.emit(AgentEvent::ToolStart {
            agent: self.name.clone(),
            id: id.into(),
            name: name.into(),
            input: input.clone(),
        });
        let mut out = tool.call(input.clone(), ctx).await;

        match self.hooks.run("PostToolUse", Some(name), json!({"tool_name": name, "tool_input": input, "tool_output": out.content, "is_error": out.is_error})).await {
            HookOutcome::Block(r) => {
                out.content.push_str(&format!("\n\n<post_tool_hook_feedback>\n{r}\n</post_tool_hook_feedback>"));
                out.is_error = true;
            }
            HookOutcome::Continue { context: Some(c) } => out.content.push_str(&format!("\n\n<post_tool_hook_output>\n{c}\n</post_tool_hook_output>")),
            _ => {}
        }

        let (clean, hits) = redact(&out.content);
        out.content = if hits > 0 {
            format!("{clean}\n[{hits} secret(s) redacted]")
        } else {
            clean
        };
        self.emit(AgentEvent::ToolEnd {
            agent: self.name.clone(),
            id: id.into(),
            name: name.into(),
            output: out.content.clone(),
            is_error: out.is_error,
        });
        out
    }

    /// Rewind files and conversation to the start of checkpoint `index`.
    pub fn rewind(&mut self, index: usize) -> Result<Vec<std::path::PathBuf>> {
        let (mc, files) = self.ctx.checkpoints.rewind(index)?;
        let mut msgs = self.messages.clone();
        msgs.truncate(mc);
        self.replace_history(msgs);
        self.ctx.read_files.lock().unwrap().clear();
        Ok(files)
    }
}
