//! Agent teams: long-lived teammates that run concurrently with the main agent, coordinate
//! through a shared task board, and talk to each other (and to the user) through mailboxes.
//!
//! * Every team member (including `main`, the lead) is an *actor*: it sleeps until it has mail
//!   (or, for teammates, a claimable task), runs one agent turn, then sleeps again.
//! * Mail arriving while an agent is mid-turn is injected at its next model call, so users and
//!   teammates can steer a running agent without interrupting it.
//! * Finishing or blocking a task automatically notifies the task's creator.
//! * Loop guard: the lead stops auto-waking after `MAX_AUTO_WAKES` teammate-triggered turns
//!   without user input, so agents can't ping-pong forever.

use serde::Serialize;
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

use crate::agent::Agent;
use crate::security::permissions::PermissionMode;
use crate::tools::{Cancel, EventSink};
use crate::types::{AgentEvent, ContentBlock};
use crate::worktree::Worktree;

pub const LEAD: &str = "main";
pub const USER: &str = "user";
const MAX_AUTO_WAKES: usize = 25;

#[derive(Debug, Clone, Serialize)]
pub struct TeamTask {
    pub id: usize,
    pub title: String,
    pub description: String,
    /// pending | in_progress | done | blocked
    pub status: String,
    pub owner: Option<String>,
    pub depends_on: Vec<usize>,
    pub result: Option<String>,
    pub created_by: String,
}

#[derive(Debug, Clone)]
pub struct Mail {
    pub from: String,
    pub content: Vec<ContentBlock>,
    /// Run the resulting turn in read-only (plan) mode, e.g. for /review.
    pub read_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberState {
    Idle,
    Running,
    Stopped,
}

#[derive(Clone, Serialize)]
pub struct MemberInfo {
    pub name: String,
    pub role: String,
    pub state: MemberState,
    pub activity: String,
    pub turns: usize,
    pub branch: Option<String>,
    #[serde(skip)]
    pub cancel: Cancel,
    #[serde(skip)]
    stop: bool,
}

#[derive(Default)]
struct State {
    tasks: Vec<TeamTask>,
    members: BTreeMap<String, MemberInfo>,
    inbox: HashMap<String, VecDeque<Mail>>,
    offered: HashMap<String, HashSet<usize>>,
    lead_auto_wakes: usize,
    generation: u64,
}

pub struct Team {
    state: Mutex<State>,
    changed: Notify,
    events: Mutex<Option<EventSink>>,
    store: Option<PathBuf>,
    handles: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    pub max_teammates: usize,
}

impl Team {
    pub fn new(store: Option<PathBuf>, max_teammates: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            changed: Notify::new(),
            events: Mutex::new(None),
            store,
            handles: Mutex::default(),
            max_teammates,
        })
    }

    pub fn set_events(&self, sink: EventSink) {
        *self.events.lock().unwrap() = Some(sink);
    }

    fn emit(&self, e: AgentEvent) {
        if let Some(s) = self.events.lock().unwrap().as_ref() {
            s(e);
        }
    }

    fn bump(&self, st: &mut State) {
        st.generation += 1;
        self.changed.notify_waiters();
    }

    fn persist(&self, st: &State) {
        if let Some(p) = &self.store {
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let members: Vec<&MemberInfo> = st.members.values().collect();
            let _ = std::fs::write(
                p,
                serde_json::to_string_pretty(&json!({"tasks": st.tasks, "members": members}))
                    .unwrap_or_default(),
            );
        }
    }

    pub fn generation(&self) -> u64 {
        self.state.lock().unwrap().generation
    }

    /// Wait until anything in the team changes, or at most 400 ms. Callers re-check their
    /// conditions in a loop, so returning on the timeout keeps a missed wake-up from turning
    /// into a hang.
    pub async fn wait_change(&self, since: u64) {
        let n = self.changed.notified();
        if self.generation() != since {
            return;
        }
        let _ = tokio::time::timeout(Duration::from_millis(400), n).await;
    }

    // ---- members ---------------------------------------------------------------------

    pub fn register(&self, name: &str, role: &str, cancel: Cancel, branch: Option<String>) {
        let mut st = self.state.lock().unwrap();
        st.members.insert(
            name.to_string(),
            MemberInfo {
                name: name.into(),
                role: role.into(),
                state: MemberState::Idle,
                activity: "starting".into(),
                turns: 0,
                branch,
                cancel,
                stop: false,
            },
        );
        self.bump(&mut st);
        self.persist(&st);
    }

    pub fn members(&self) -> Vec<MemberInfo> {
        self.state
            .lock()
            .unwrap()
            .members
            .values()
            .cloned()
            .collect()
    }

    pub fn is_member(&self, name: &str) -> bool {
        self.state.lock().unwrap().members.contains_key(name)
    }

    pub fn teammate_count(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .members
            .values()
            .filter(|m| m.name != LEAD && m.state != MemberState::Stopped)
            .count()
    }

    pub fn set_state(&self, name: &str, state: MemberState, activity: &str) {
        let mut st = self.state.lock().unwrap();
        if let Some(m) = st.members.get_mut(name) {
            if m.state == state && m.activity == activity {
                return;
            }
            m.state = state;
            m.activity = activity.to_string();
            if state == MemberState::Running {
                m.turns += 1;
            }
        }
        self.bump(&mut st);
        self.persist(&st);
        drop(st);
        let s = match state {
            MemberState::Idle => "idle",
            MemberState::Running => "running",
            MemberState::Stopped => "stopped",
        };
        self.emit(AgentEvent::AgentStatus {
            agent: name.into(),
            status: s.into(),
            detail: activity.into(),
        });
    }

    pub fn note_activity(&self, name: &str, activity: &str) {
        if let Some(m) = self.state.lock().unwrap().members.get_mut(name) {
            m.activity = activity.chars().take(80).collect();
        }
    }

    pub fn request_stop(&self, name: &str) -> bool {
        let mut st = self.state.lock().unwrap();
        let found = match st.members.get_mut(name) {
            Some(m) if m.name != LEAD => {
                m.stop = true;
                m.cancel.cancel();
                true
            }
            _ => false,
        };
        self.bump(&mut st);
        found
    }

    fn should_stop(&self, name: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .members
            .get(name)
            .map(|m| m.stop)
            .unwrap_or(true)
    }

    pub fn cancel_of(&self, name: &str) -> Option<Cancel> {
        self.state
            .lock()
            .unwrap()
            .members
            .get(name)
            .map(|m| m.cancel.clone())
    }

    // ---- mail ------------------------------------------------------------------------

    /// Deliver a message. `to` may be a member, "main"/"lead", "user", or "all".
    pub fn send(
        &self,
        from: &str,
        to: &str,
        content: Vec<ContentBlock>,
        read_only: bool,
    ) -> Result<String, String> {
        let to = if to == "lead" { LEAD } else { to };
        let text: String = content
            .iter()
            .filter_map(|b| {
                if let ContentBlock::Text { text } = b {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect();
        let mut st = self.state.lock().unwrap();
        let targets: Vec<String> = if to == "all" {
            st.members
                .keys()
                .filter(|k| k.as_str() != from)
                .cloned()
                .collect()
        } else if to == USER {
            vec![]
        } else if st.members.contains_key(to) {
            vec![to.to_string()]
        } else {
            let known: Vec<String> = st.members.keys().cloned().collect();
            return Err(format!(
                "no team member named '{to}'. Members: {}, user, all",
                known.join(", ")
            ));
        };
        for t in &targets {
            st.inbox.entry(t.clone()).or_default().push_back(Mail {
                from: from.into(),
                content: content.clone(),
                read_only,
            });
        }
        if from == USER {
            st.lead_auto_wakes = 0;
        }
        self.bump(&mut st);
        drop(st);
        self.emit(AgentEvent::TeamMessage {
            from: from.into(),
            to: to.into(),
            text,
        });
        Ok(if to == "all" {
            format!("broadcast to {} member(s)", targets.len())
        } else {
            format!("delivered to {to}")
        })
    }

    pub fn take_mail(&self, name: &str) -> Vec<Mail> {
        let mut st = self.state.lock().unwrap();
        st.inbox
            .get_mut(name)
            .map(|q| q.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn has_mail(&self, name: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .inbox
            .get(name)
            .map(|q| !q.is_empty())
            .unwrap_or(false)
    }

    // ---- task board ------------------------------------------------------------------

    pub fn create_task(
        &self,
        by: &str,
        title: &str,
        description: &str,
        assignee: Option<&str>,
        depends_on: Vec<usize>,
    ) -> Result<TeamTask, String> {
        let mut st = self.state.lock().unwrap();
        if let Some(a) = assignee {
            if !st.members.contains_key(a) {
                return Err(format!("unknown assignee '{a}'"));
            }
        }
        for d in &depends_on {
            if !st.tasks.iter().any(|t| t.id == *d) {
                return Err(format!("depends_on refers to unknown task #{d}"));
            }
        }
        let t = TeamTask {
            id: st.tasks.len() + 1,
            title: title.into(),
            description: description.into(),
            status: "pending".into(),
            owner: assignee.map(String::from),
            depends_on,
            result: None,
            created_by: by.into(),
        };
        st.tasks.push(t.clone());
        self.bump(&mut st);
        self.persist(&st);
        drop(st);
        self.emit(AgentEvent::TaskUpdated { task: json!(t) });
        Ok(t)
    }

    pub fn tasks(&self) -> Vec<TeamTask> {
        self.state.lock().unwrap().tasks.clone()
    }

    fn deps_done(st: &State, t: &TeamTask) -> bool {
        t.depends_on
            .iter()
            .all(|d| st.tasks.iter().any(|x| x.id == *d && x.status == "done"))
    }

    pub fn claim(&self, agent: &str, id: usize) -> Result<TeamTask, String> {
        let mut st = self.state.lock().unwrap();
        let idx = st
            .tasks
            .iter()
            .position(|t| t.id == id)
            .ok_or(format!("no task #{id}"))?;
        let t = st.tasks[idx].clone();
        if t.status != "pending" {
            return Err(format!(
                "task #{id} is {} (owner: {})",
                t.status,
                t.owner.unwrap_or_default()
            ));
        }
        if let Some(o) = &t.owner {
            if o != agent {
                return Err(format!("task #{id} is assigned to {o}"));
            }
        }
        if !Self::deps_done(&st, &t) {
            return Err(format!("task #{id} is waiting on tasks {:?}", t.depends_on));
        }
        st.tasks[idx].status = "in_progress".into();
        st.tasks[idx].owner = Some(agent.into());
        let t = st.tasks[idx].clone();
        self.bump(&mut st);
        self.persist(&st);
        drop(st);
        self.emit(AgentEvent::TaskUpdated { task: json!(t) });
        Ok(t)
    }

    pub fn update_task(
        &self,
        agent: &str,
        id: usize,
        status: &str,
        result: Option<&str>,
    ) -> Result<TeamTask, String> {
        if !["pending", "in_progress", "done", "blocked"].contains(&status) {
            return Err("status must be pending | in_progress | done | blocked".into());
        }
        let mut st = self.state.lock().unwrap();
        let idx = st
            .tasks
            .iter()
            .position(|t| t.id == id)
            .ok_or(format!("no task #{id}"))?;
        if let Some(o) = &st.tasks[idx].owner {
            if o != agent && agent != LEAD {
                return Err(format!("task #{id} belongs to {o}"));
            }
        }
        st.tasks[idx].status = status.into();
        if st.tasks[idx].owner.is_none() {
            st.tasks[idx].owner = Some(agent.into());
        }
        if let Some(r) = result {
            st.tasks[idx].result = Some(r.into());
        }
        let t = st.tasks[idx].clone();
        self.bump(&mut st);
        self.persist(&st);
        drop(st);
        self.emit(AgentEvent::TaskUpdated { task: json!(t) });
        // Deterministic hand-off: tell whoever created the task.
        if (status == "done" || status == "blocked")
            && t.created_by != agent
            && t.created_by != USER
        {
            let msg = format!(
                "Task #{} \"{}\" is {status} (by {agent}).{}",
                t.id,
                t.title,
                t.result
                    .as_ref()
                    .map(|r| format!("\nResult: {r}"))
                    .unwrap_or_default()
            );
            let _ = self.send(
                agent,
                &t.created_by,
                vec![ContentBlock::Text { text: msg }],
                false,
            );
        }
        Ok(t)
    }

    /// Next task a teammate could pick up that hasn't been offered to it yet.
    fn next_offer(&self, agent: &str) -> Option<TeamTask> {
        let mut st = self.state.lock().unwrap();
        let cand = st
            .tasks
            .iter()
            .filter(|t| {
                t.status == "pending" && t.owner.as_deref().map(|o| o == agent).unwrap_or(true)
            })
            .filter(|t| Self::deps_done(&st, t))
            .find(|t| {
                !st.offered
                    .get(agent)
                    .map(|s| s.contains(&t.id))
                    .unwrap_or(false)
            })
            .cloned();
        if let Some(t) = &cand {
            st.offered.entry(agent.into()).or_default().insert(t.id);
        }
        cand
    }

    pub fn board_text(&self) -> String {
        let st = self.state.lock().unwrap();
        let mut s = String::from("Members:\n");
        for m in st.members.values() {
            s += &format!(
                "  {:<14} {:<8} {:?}  {}{}\n",
                m.name,
                m.role,
                m.state,
                m.activity,
                m.branch
                    .as_ref()
                    .map(|b| format!("  [branch {b}]"))
                    .unwrap_or_default()
            );
        }
        s += "Tasks:\n";
        if st.tasks.is_empty() {
            s += "  (none)\n";
        }
        for t in &st.tasks {
            s += &format!(
                "  #{:<3} [{:<11}] {:<40} owner: {}{}{}\n",
                t.id,
                t.status,
                t.title,
                t.owner.clone().unwrap_or_else(|| "-".into()),
                if t.depends_on.is_empty() {
                    String::new()
                } else {
                    format!("  after {:?}", t.depends_on)
                },
                t.result
                    .as_ref()
                    .map(|r| format!(
                        "\n        result: {}",
                        r.chars().take(200).collect::<String>()
                    ))
                    .unwrap_or_default()
            );
        }
        s
    }

    /// True when no teammate is working, nobody has unread mail, and no task can be picked up.
    pub fn is_quiet(&self, ignore_lead_mail: bool) -> bool {
        let st = self.state.lock().unwrap();
        let busy = st
            .members
            .values()
            .any(|m| m.name != LEAD && m.state == MemberState::Running);
        let mail = st.inbox.iter().any(|(k, q)| {
            !q.is_empty()
                && !(ignore_lead_mail && k == LEAD)
                && st
                    .members
                    .get(k)
                    .map(|m| m.state != MemberState::Stopped)
                    .unwrap_or(false)
        });
        let claimable = st
            .members
            .values()
            .filter(|m| m.name != LEAD && m.state != MemberState::Stopped)
            .any(|m| {
                st.tasks.iter().any(|t| {
                    t.status == "pending"
                        && t.owner.as_deref().map(|o| o == m.name).unwrap_or(true)
                        && Self::deps_done(&st, t)
                        && !st
                            .offered
                            .get(&m.name)
                            .map(|s| s.contains(&t.id))
                            .unwrap_or(false)
                })
            });
        !busy && !mail && !claimable
    }

    /// If tasks remain unfinished, a (signature, report) describing the stalled board.
    pub fn stall_report(&self) -> Option<(String, String)> {
        let open: Vec<TeamTask> = self
            .tasks()
            .into_iter()
            .filter(|t| t.status == "pending" || t.status == "in_progress")
            .collect();
        if open.is_empty() {
            return None;
        }
        let sig = open
            .iter()
            .map(|t| format!("{}:{}:{:?}", t.id, t.status, t.owner))
            .collect::<Vec<_>>()
            .join(",");
        Some((
            sig,
            format!(
                "All teammates are idle but {} task(s) are unfinished. Decide what to do: re-brief or message the owner, reassign, \
                 create follow-up tasks, finish the work yourself, or stop the team.\n\n{}",
                open.len(),
                self.board_text()
            ),
        ))
    }

    pub fn add_handle(&self, h: tokio::task::JoinHandle<()>) {
        self.handles.lock().unwrap().push(h);
    }

    /// Stop all teammates and wait (bounded) for them to wind down.
    pub async fn shutdown(&self) {
        let names: Vec<String> = self
            .members()
            .into_iter()
            .map(|m| m.name)
            .filter(|n| n != LEAD)
            .collect();
        for n in names {
            self.request_stop(&n);
        }
        let hs: Vec<_> = self.handles.lock().unwrap().drain(..).collect();
        for h in hs {
            let _ = tokio::time::timeout(Duration::from_secs(10), h).await;
        }
    }

    fn lead_may_auto_wake(&self, mails: &[Mail]) -> bool {
        let mut st = self.state.lock().unwrap();
        if mails.iter().any(|m| m.from == USER) {
            st.lead_auto_wakes = 0;
            return true;
        }
        st.lead_auto_wakes += 1;
        st.lead_auto_wakes <= MAX_AUTO_WAKES
    }
}

/// Render a batch of mail as the content of one user turn.
pub fn mail_to_content(mails: Vec<Mail>, recipient: &str) -> Vec<ContentBlock> {
    let mut out = vec![];
    for m in mails {
        if m.from == USER && recipient == LEAD {
            out.extend(m.content);
        } else {
            let text: String = m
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
            out.push(ContentBlock::Text {
                text: format!(
                    "<team_message from=\"{}\">\n{}\n</team_message>",
                    m.from, text
                ),
            });
            out.extend(
                m.content
                    .into_iter()
                    .filter(|b| matches!(b, ContentBlock::Image { .. })),
            );
        }
    }
    out
}

/// Run an agent as a team actor in the background until it is stopped.
pub fn spawn_actor(
    team: Arc<Team>,
    agent: Arc<tokio::sync::Mutex<Agent>>,
    name: String,
    worktree: Option<Worktree>,
) -> tokio::task::JoinHandle<()> {
    let is_lead = name == LEAD;
    tokio::spawn(Box::pin(async move {
        team.set_state(&name, MemberState::Idle, "waiting for work");
        loop {
            // Wait for work: mail, or (teammates) a task that can be claimed.
            let (content, read_only) = loop {
                // Read the generation before checking anything, so a change that lands
                // between the checks and the wait (such as a stop request) wakes us at once.
                let gen = team.generation();
                if !is_lead && team.should_stop(&name) {
                    break (vec![], false);
                }
                let mails = team.take_mail(&name);
                if !mails.is_empty() {
                    if is_lead && !team.lead_may_auto_wake(&mails) {
                        team.emit(AgentEvent::Notice {
                            message: "main paused after many teammate-triggered turns; send it a message to continue".into(),
                        });
                        team.wait_change(gen).await;
                        continue;
                    }
                    let ro = mails.iter().any(|m| m.read_only);
                    break (mail_to_content(mails, &name), ro);
                }
                if !is_lead {
                    if let Some(t) = team.next_offer(&name) {
                        let text = format!(
                            "Task #{} is available on the team board: \"{}\"\n{}\nClaim it with TeamTaskClaim, do the work, then TeamTaskUpdate it to done (with a concise result) or blocked.",
                            t.id, t.title, t.description
                        );
                        break (vec![ContentBlock::Text { text }], false);
                    }
                }
                team.wait_change(gen).await;
            };
            if content.is_empty() {
                break;
            }
            team.set_state(&name, MemberState::Running, "working");
            let mut a = agent.lock().await;
            let prev_mode = a.perms().mode();
            if read_only {
                a.perms().set_mode(PermissionMode::Plan);
            }
            let res = a.run(content).await;
            if read_only {
                a.perms().set_mode(prev_mode);
            }
            drop(a);
            if let Err(e) = res {
                let msg = format!("{e:#}");
                if msg.contains("interrupted") {
                    team.emit(AgentEvent::Notice {
                        message: format!("[{name}] interrupted"),
                    });
                } else {
                    team.emit(AgentEvent::Notice {
                        message: format!("[{name}] error: {msg}"),
                    });
                    if !is_lead {
                        let _ = team.send(
                            &name,
                            LEAD,
                            vec![ContentBlock::Text {
                                text: format!("I hit an error and stopped my turn: {msg}"),
                            }],
                            false,
                        );
                    }
                }
            }
            if !is_lead && team.should_stop(&name) {
                break;
            }
            team.set_state(&name, MemberState::Idle, "waiting for work");
        }
        if let Some(w) = worktree {
            let report = w.finish();
            let _ = team.send(
                &name,
                LEAD,
                vec![ContentBlock::Text {
                    text: format!("[{name} worktree] {report}"),
                }],
                false,
            );
        }
        team.set_state(&name, MemberState::Stopped, "stopped");
    }))
}

/// Headless / SDK driver: after the lead's first turn, keep the team going until it is quiet,
/// waking the lead whenever teammates send it mail. Returns the lead's last result.
pub async fn drive_until_quiet(
    agent: &mut Agent,
    team: &Arc<Team>,
    first_result: String,
) -> anyhow::Result<String> {
    let res = drive_loop(agent, team, first_result).await;
    // Always stop the teammates, even when a lead turn failed.
    team.shutdown().await;
    let mut last = res?;
    // Deliver worktree reports etc. that arrived during shutdown.
    let mails = team.take_mail(LEAD);
    if !mails.is_empty() {
        last = agent.run(mail_to_content(mails, LEAD)).await?;
    }
    Ok(last)
}

async fn drive_loop(
    agent: &mut Agent,
    team: &Arc<Team>,
    first_result: String,
) -> anyhow::Result<String> {
    let mut last = first_result;
    let mut wakes = 0;
    let mut stalled_sig: Option<String> = None;
    loop {
        let gen = team.generation();
        if team.teammate_count() == 0 && !team.has_mail(LEAD) {
            break;
        }
        let mails = team.take_mail(LEAD);
        if !mails.is_empty() {
            wakes += 1;
            if wakes > MAX_AUTO_WAKES {
                break;
            }
            team.set_state(LEAD, MemberState::Running, "processing team messages");
            last = agent.run(mail_to_content(mails, LEAD)).await?;
            team.set_state(LEAD, MemberState::Idle, "waiting for work");
            continue;
        }
        if team.is_quiet(false) {
            // Everyone is idle. If work is unfinished, tell the lead once per distinct board state.
            match team.stall_report() {
                Some((sig, report)) if stalled_sig.as_deref() != Some(sig.as_str()) => {
                    stalled_sig = Some(sig);
                    let _ = team.send(
                        "team",
                        LEAD,
                        vec![ContentBlock::Text { text: report }],
                        false,
                    );
                    continue;
                }
                _ => break,
            }
        }
        team.wait_change(gen).await;
    }
    Ok(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Vec<ContentBlock> {
        vec![ContentBlock::Text { text: s.into() }]
    }

    fn team() -> Arc<Team> {
        let t = Team::new(None, 3);
        t.register(LEAD, "lead", Cancel::default(), None);
        t.register("alice", "teammate", Cancel::default(), None);
        t.register("bob", "teammate", Cancel::default(), None);
        t
    }

    #[test]
    fn claim_rules_and_dependencies() {
        let t = team();
        t.create_task(LEAD, "api", "build api", None, vec![])
            .unwrap();
        t.create_task(LEAD, "ui", "build ui", Some("bob"), vec![1])
            .unwrap();
        assert!(t.claim("alice", 2).unwrap_err().contains("assigned to bob"));
        assert!(t.claim("bob", 2).unwrap_err().contains("waiting on"));
        t.claim("alice", 1).unwrap();
        assert!(t.claim("bob", 1).is_err(), "double claim must fail");
        assert!(t
            .update_task("bob", 1, "done", None)
            .unwrap_err()
            .contains("belongs to alice"));
        t.update_task("alice", 1, "done", Some("ok")).unwrap();
        t.claim("bob", 2).unwrap();
    }

    #[test]
    fn completion_notifies_creator_and_broadcast() {
        let t = team();
        t.create_task(LEAD, "api", "x", None, vec![]).unwrap();
        t.claim("alice", 1).unwrap();
        t.update_task("alice", 1, "done", Some("shipped")).unwrap();
        let mail = t.take_mail(LEAD);
        assert_eq!(mail.len(), 1);
        assert_eq!(mail[0].from, "alice");
        t.send("alice", "all", text("hi"), false).unwrap();
        assert_eq!(t.take_mail("bob").len(), 1);
        assert_eq!(t.take_mail(LEAD).len(), 1);
        assert!(
            t.take_mail("alice").is_empty(),
            "sender doesn't get its own broadcast"
        );
        assert!(t.send("alice", "nobody", text("x"), false).is_err());
    }

    #[test]
    fn offers_each_task_once_and_quiet_detection() {
        let t = team();
        t.create_task(LEAD, "a", "x", Some("alice"), vec![])
            .unwrap();
        assert!(!t.is_quiet(false));
        assert_eq!(t.next_offer("alice").map(|x| x.id), Some(1));
        assert!(t.next_offer("alice").is_none());
        assert!(
            t.next_offer("bob").is_none(),
            "assigned task isn't offered to others"
        );
        assert!(t.is_quiet(false));
        assert!(t.stall_report().is_some());
    }

    #[test]
    fn lead_auto_wake_budget_resets_on_user_mail() {
        let t = team();
        let from = |f: &str| {
            vec![Mail {
                from: f.into(),
                content: text("x"),
                read_only: false,
            }]
        };
        for _ in 0..MAX_AUTO_WAKES {
            assert!(t.lead_may_auto_wake(&from("alice")));
        }
        assert!(!t.lead_may_auto_wake(&from("alice")));
        assert!(t.lead_may_auto_wake(&from(USER)));
        assert!(t.lead_may_auto_wake(&from("alice")));
    }
}
