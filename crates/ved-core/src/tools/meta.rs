//! Harness tools: TodoWrite, Skill, Memory, ExitPlanMode, Task (subagents) and the MCP bridge.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;

use super::{s, truncate_middle, Tool, ToolCtx, ToolOutput};
use crate::mcp::{McpClient, McpToolInfo};
use crate::security::permissions::{PermissionMode, ToolKind};
use crate::security::secrets::redact;
use crate::types::ImageData;

pub struct TodoWriteTool;

#[async_trait]
impl Tool for TodoWriteTool {
    fn name(&self) -> String {
        "TodoWrite".into()
    }
    fn description(&self) -> String {
        "Maintain a task list for multi-step work. Send the full list each time. Keep exactly one item in_progress; mark items completed as soon as they are done.".into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{"todos":{"type":"array","items":{"type":"object","properties":{
            "content":{"type":"string"},"status":{"type":"string","enum":["pending","in_progress","completed"]}},"required":["content","status"]}}},"required":["todos"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Meta
    }
    fn summarize(&self, input: &Value) -> String {
        let t = input["todos"].as_array().cloned().unwrap_or_default();
        t.iter()
            .map(|i| {
                let mark = match i["status"].as_str() {
                    Some("completed") => "[x]",
                    Some("in_progress") => "[>]",
                    _ => "[ ]",
                };
                format!("{mark} {}", i["content"].as_str().unwrap_or(""))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let todos = input["todos"].as_array().cloned().unwrap_or_default();
        *ctx.todos.lock().unwrap() = todos;
        ToolOutput::ok("Todo list updated")
    }
}

pub struct SkillTool;

#[async_trait]
impl Tool for SkillTool {
    fn name(&self) -> String {
        "Skill".into()
    }
    fn description(&self) -> String {
        "Load the full instructions of an available skill by name (see the skills list in the system prompt) before doing that kind of task.".into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Meta
    }
    fn concurrency_safe(&self) -> bool {
        true
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let name = s(&input, "name").unwrap_or("");
        match ctx.extensions.skills.iter().find(|k| k.name == name) {
            Some(k) => ToolOutput::ok(format!(
                "# Skill: {}\nSkill directory (scripts/resources referenced below live here): {}\n\n{}",
                k.name,
                k.dir.display(),
                k.body
            )),
            None => ToolOutput::err(format!(
                "no skill named '{name}'. Available: {}",
                ctx.extensions.skills.iter().map(|k| k.name.as_str()).collect::<Vec<_>>().join(", ")
            )),
        }
    }
}

pub struct MemoryTool;

#[async_trait]
impl Tool for MemoryTool {
    fn name(&self) -> String {
        "Memory".into()
    }
    fn description(&self) -> String {
        "Save a durable fact for future sessions in this project (build commands, conventions, gotchas, user preferences). One concise sentence. Never store secrets.".into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{"note":{"type":"string"}},"required":["note"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Meta
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let note = s(&input, "note").unwrap_or("").trim();
        if note.is_empty() || note.len() > 500 {
            return ToolOutput::err("note must be 1-500 characters");
        }
        let (clean, hits) = redact(note);
        if hits > 0 {
            return ToolOutput::err("refusing to store something that looks like a secret");
        }
        match crate::instructions::append_memory(&ctx.project_dir, &clean) {
            Ok(_) => ToolOutput::ok("Saved to project memory"),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

pub struct ExitPlanModeTool;

#[async_trait]
impl Tool for ExitPlanModeTool {
    fn name(&self) -> String {
        "ExitPlanMode".into()
    }
    fn description(&self) -> String {
        "In plan mode: present your finished implementation plan (markdown) to the user for approval. If approved, plan mode ends and you may implement it.".into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{"plan":{"type":"string"}},"required":["plan"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Meta
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        if ctx.perms.mode() != PermissionMode::Plan {
            return ToolOutput::err("not in plan mode");
        }
        let plan = s(&input, "plan").unwrap_or("");
        match ctx.approver.approve_plan(plan).await {
            Some(mode) => {
                ctx.perms.set_mode(mode);
                ToolOutput::ok(format!("User approved the plan. Permission mode is now {mode:?}. Proceed with the implementation."))
            }
            None => ToolOutput::err("User did not approve the plan. Stay in plan mode; ask what to change or refine the plan."),
        }
    }
}

pub struct TaskTool;

#[async_trait]
impl Tool for TaskTool {
    fn name(&self) -> String {
        "Task".into()
    }
    fn description(&self) -> String {
        "Delegate a self-contained task to a subagent with its own fresh context; it returns a final report. \
         Use for broad searches, independent sub-problems, or reviews. Several Task calls in one turn run in parallel. \
         Set isolation=\"worktree\" when parallel subagents will edit files, so each works on its own git branch."
            .into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{
            "description":{"type":"string","description":"3-6 word label"},
            "prompt":{"type":"string","description":"Complete, standalone instructions incl. what to return"},
            "agent_type":{"type":"string","description":"Name of a defined subagent (optional)"},
            "isolation":{"type":"string","enum":["none","worktree"]},
            "model":{"type":"string","enum":["main","small"],"description":"small: a faster, cheaper model, good for searches, lookups and summaries. Default: the agent type's model, else main"}},"required":["description","prompt"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Meta
    }
    fn concurrency_safe(&self) -> bool {
        true
    }
    fn summarize(&self, input: &Value) -> String {
        format!(
            "{} [{}]",
            s(input, "description").unwrap_or(""),
            s(input, "agent_type").unwrap_or("general")
        )
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(runner) = ctx.subagents.clone() else {
            return ToolOutput::err("subagents are not available at this depth");
        };
        let worktree = s(&input, "isolation") == Some("worktree");
        match runner
            .run_subagent(
                s(&input, "agent_type").map(String::from),
                s(&input, "description").unwrap_or("subtask").into(),
                s(&input, "prompt").unwrap_or("").into(),
                worktree,
                ctx,
                s(&input, "model").map(String::from),
            )
            .await
        {
            Ok(r) => ToolOutput::ok(r),
            Err(e) => ToolOutput::err(format!("subagent failed: {e}")),
        }
    }
}

pub struct McpTool {
    pub client: Arc<McpClient>,
    pub info: McpToolInfo,
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> String {
        let clean = |s: &str| {
            s.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect::<String>()
        };
        format!(
            "mcp__{}__{}",
            clean(&self.client.server),
            clean(&self.info.name)
        )
    }
    fn description(&self) -> String {
        format!(
            "[MCP server '{}'] {}",
            self.client.server, self.info.description
        )
    }
    fn schema(&self) -> Value {
        self.info.input_schema.clone()
    }
    fn kind(&self) -> ToolKind {
        ToolKind::External
    }
    async fn call(&self, input: Value, _ctx: &ToolCtx) -> ToolOutput {
        match self.client.call_tool(&self.info.name, input).await {
            Ok((text, images, is_error)) => ToolOutput {
                content: format!(
                    "<mcp_result server=\"{}\">\n{}\n</mcp_result>",
                    self.client.server,
                    truncate_middle(&text, 40_000)
                ),
                is_error,
                images: images
                    .into_iter()
                    .map(|(data, media_type)| ImageData { media_type, data })
                    .collect(),
            },
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}
