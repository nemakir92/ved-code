//! Team tools: spawn/stop teammates, message any agent, and work a shared task board.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;

use super::{s, Tool, ToolCtx, ToolOutput};
use crate::security::permissions::ToolKind;
use crate::team::{self, LEAD};
use crate::types::ContentBlock;

macro_rules! meta_tool {
    ($t:ident, $name:expr) => {
        pub struct $t;
        impl $t {
            const NAME: &'static str = $name;
        }
    };
}

meta_tool!(SpawnTeammate, "SpawnTeammate");
meta_tool!(StopTeammate, "StopTeammate");
meta_tool!(SendMessage, "SendMessage");
meta_tool!(TeamBoard, "TeamBoard");
meta_tool!(TeamTaskCreate, "TeamTaskCreate");
meta_tool!(TeamTaskClaim, "TeamTaskClaim");
meta_tool!(TeamTaskUpdate, "TeamTaskUpdate");

/// Tools only the lead gets.
pub const LEAD_ONLY: &[&str] = &["SpawnTeammate", "StopTeammate"];

pub fn tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(SpawnTeammate),
        Arc::new(StopTeammate),
        Arc::new(SendMessage),
        Arc::new(TeamBoard),
        Arc::new(TeamTaskCreate),
        Arc::new(TeamTaskClaim),
        Arc::new(TeamTaskUpdate),
    ]
}

fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 24
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !["main", "lead", "user", "all"].contains(&n)
}

#[async_trait]
impl Tool for SpawnTeammate {
    fn name(&self) -> String {
        Self::NAME.into()
    }
    fn description(&self) -> String {
        "Start a long-lived teammate: an independent agent that works in parallel with you, keeps its own context between turns, \
         picks up tasks from the team board, and talks to you and other teammates with SendMessage. Use for larger efforts that \
         split into parallel workstreams (e.g. backend + frontend + tests); for a one-off lookup use Task instead. \
         Set isolation=\"worktree\" when teammates edit code in parallel. After delegating, END YOUR TURN — you are woken \
         automatically when teammates message you or finish tasks. Don't poll."
            .into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{
            "name":{"type":"string","description":"short lowercase id, e.g. backend, tests"},
            "prompt":{"type":"string","description":"the teammate's brief: goal, scope, constraints, and when/what to report"},
            "agent_type":{"type":"string","description":"optional agent definition to use as its role"},
            "isolation":{"type":"string","enum":["none","worktree"]}},"required":["name","prompt"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Meta
    }
    fn summarize(&self, input: &Value) -> String {
        format!(
            "{} {}",
            s(input, "name").unwrap_or(""),
            if s(input, "isolation") == Some("worktree") {
                "(worktree)"
            } else {
                ""
            }
        )
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        if ctx.agent_name != LEAD {
            return ToolOutput::err("only the lead (main) can spawn teammates");
        }
        let name = s(&input, "name").unwrap_or("").to_string();
        if !valid_name(&name) {
            return ToolOutput::err(
                "name must be 1-24 chars of a-z, 0-9, '-' and not main/lead/user/all",
            );
        }
        if ctx.team.is_member(&name) {
            return ToolOutput::err(format!("a teammate named '{name}' already exists"));
        }
        if ctx.team.teammate_count() >= ctx.team.max_teammates {
            return ToolOutput::err(format!(
                "team is full ({} teammates); stop one first",
                ctx.team.max_teammates
            ));
        }
        let Some(runner) = ctx.subagents.clone() else {
            return ToolOutput::err("teammates are not available here");
        };
        let worktree = s(&input, "isolation") == Some("worktree");
        let (agent, wt) = match runner.build_teammate(
            &name,
            s(&input, "agent_type").map(String::from),
            worktree,
            ctx,
        ) {
            Ok(x) => x,
            Err(e) => return ToolOutput::err(format!("could not start teammate: {e:#}")),
        };
        let cancel = agent.ctx.cancel.clone();
        let branch = wt.as_ref().map(|w| w.branch.clone());
        ctx.team.register(
            &name,
            s(&input, "agent_type").unwrap_or("teammate"),
            cancel,
            branch.clone(),
        );
        let prompt = s(&input, "prompt").unwrap_or("").to_string();
        let _ = ctx.team.send(
            LEAD,
            &name,
            vec![ContentBlock::Text { text: prompt }],
            false,
        );
        let h = team::spawn_actor(
            ctx.team.clone(),
            Arc::new(tokio::sync::Mutex::new(agent)),
            name.clone(),
            wt,
        );
        ctx.team.add_handle(h);
        ToolOutput::ok(format!(
            "Teammate '{name}' started{}. It works in the background; its messages and task updates will reach you automatically. \
             Create board tasks with TeamTaskCreate (assignee optional) and end your turn when you've delegated.",
            branch.map(|b| format!(" on branch {b}")).unwrap_or_default()
        ))
    }
}

#[async_trait]
impl Tool for StopTeammate {
    fn name(&self) -> String {
        Self::NAME.into()
    }
    fn description(&self) -> String {
        "Stop a teammate (or \"all\") when its work is finished. Its worktree, if any, is kept if it has changes.".into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Meta
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let name = s(&input, "name").unwrap_or("");
        if name == "all" {
            let names: Vec<String> = ctx
                .team
                .members()
                .into_iter()
                .map(|m| m.name)
                .filter(|n| n != LEAD)
                .collect();
            for n in &names {
                ctx.team.request_stop(n);
            }
            return ToolOutput::ok(format!("stopping {} teammate(s)", names.len()));
        }
        if ctx.team.request_stop(name) {
            ToolOutput::ok(format!("stopping {name}"))
        } else {
            ToolOutput::err(format!("no teammate named '{name}'"))
        }
    }
}

#[async_trait]
impl Tool for SendMessage {
    fn name(&self) -> String {
        Self::NAME.into()
    }
    fn description(&self) -> String {
        "Send a message to a team member by name, \"main\" (the lead), \"all\", or \"user\" (shown to the human). \
         Messages are delivered at the recipient's next step, even if it is busy. Be concise and specific."
            .into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{"to":{"type":"string"},"message":{"type":"string"}},"required":["to","message"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Meta
    }
    fn concurrency_safe(&self) -> bool {
        true
    }
    fn summarize(&self, input: &Value) -> String {
        format!("→ {}", s(input, "to").unwrap_or(""))
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let to = s(&input, "to").unwrap_or("");
        let msg = s(&input, "message").unwrap_or("").to_string();
        if msg.trim().is_empty() {
            return ToolOutput::err("message is empty");
        }
        if to == ctx.agent_name {
            return ToolOutput::err("you can't message yourself");
        }
        match ctx.team.send(
            &ctx.agent_name,
            to,
            vec![ContentBlock::Text { text: msg }],
            false,
        ) {
            Ok(r) => ToolOutput::ok(r),
            Err(e) => ToolOutput::err(e),
        }
    }
}

#[async_trait]
impl Tool for TeamBoard {
    fn name(&self) -> String {
        Self::NAME.into()
    }
    fn description(&self) -> String {
        "Show the team: members with their state and the shared task board (ids, status, owners, dependencies, results).".into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{}})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Meta
    }
    fn concurrency_safe(&self) -> bool {
        true
    }
    async fn call(&self, _input: Value, ctx: &ToolCtx) -> ToolOutput {
        ToolOutput::ok(ctx.team.board_text())
    }
}

#[async_trait]
impl Tool for TeamTaskCreate {
    fn name(&self) -> String {
        Self::NAME.into()
    }
    fn description(&self) -> String {
        "Add a task to the shared team board. Leave assignee empty to let any idle teammate claim it; use depends_on to order work. \
         You'll be notified automatically when it is done or blocked."
            .into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{
            "title":{"type":"string"},"description":{"type":"string"},
            "assignee":{"type":"string"},"depends_on":{"type":"array","items":{"type":"integer"}}},"required":["title","description"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Meta
    }
    fn summarize(&self, input: &Value) -> String {
        format!(
            "{}{}",
            s(input, "title").unwrap_or(""),
            s(input, "assignee")
                .map(|a| format!(" → {a}"))
                .unwrap_or_default()
        )
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let deps: Vec<usize> = input["depends_on"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_u64().map(|x| x as usize))
                    .collect()
            })
            .unwrap_or_default();
        match ctx.team.create_task(
            &ctx.agent_name,
            s(&input, "title").unwrap_or("untitled"),
            s(&input, "description").unwrap_or(""),
            s(&input, "assignee").filter(|a| !a.is_empty()),
            deps,
        ) {
            Ok(t) => ToolOutput::ok(format!("created task #{}", t.id)),
            Err(e) => ToolOutput::err(e),
        }
    }
}

#[async_trait]
impl Tool for TeamTaskClaim {
    fn name(&self) -> String {
        Self::NAME.into()
    }
    fn description(&self) -> String {
        "Claim a pending task from the team board (atomic: fails if someone else has it or its dependencies aren't done).".into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{"id":{"type":"integer"}},"required":["id"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Meta
    }
    fn summarize(&self, input: &Value) -> String {
        format!("#{}", input["id"])
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let id = input["id"].as_u64().unwrap_or(0) as usize;
        match ctx.team.claim(&ctx.agent_name, id) {
            Ok(t) => {
                ctx.team
                    .note_activity(&ctx.agent_name, &format!("task #{}: {}", t.id, t.title));
                ToolOutput::ok(format!(
                    "claimed task #{}: {}\n{}",
                    t.id, t.title, t.description
                ))
            }
            Err(e) => ToolOutput::err(e),
        }
    }
}

#[async_trait]
impl Tool for TeamTaskUpdate {
    fn name(&self) -> String {
        Self::NAME.into()
    }
    fn description(&self) -> String {
        "Update a team task's status: in_progress, done (include a concise result: what changed, where, how verified) or blocked (say why).".into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{
            "id":{"type":"integer"},"status":{"type":"string","enum":["pending","in_progress","done","blocked"]},
            "result":{"type":"string"}},"required":["id","status"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Meta
    }
    fn summarize(&self, input: &Value) -> String {
        format!("#{} → {}", input["id"], s(input, "status").unwrap_or(""))
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let id = input["id"].as_u64().unwrap_or(0) as usize;
        match ctx.team.update_task(
            &ctx.agent_name,
            id,
            s(&input, "status").unwrap_or(""),
            s(&input, "result"),
        ) {
            Ok(t) => ToolOutput::ok(format!("task #{} is now {}", t.id, t.status)),
            Err(e) => ToolOutput::err(e),
        }
    }
}
