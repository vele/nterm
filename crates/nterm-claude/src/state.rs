//! A model of one Claude Code session, updated from hook messages.
//!
//! nterm keeps one [`ClaudeSession`] per pane and feeds it every
//! [`HookMessage`] decoded from that pane's output. The model never reads the
//! clock itself: callers pass `now`, which keeps it testable and lets the UI
//! decide what "stale" means (Claude Code fires no hook when the user
//! interrupts a turn with Esc, or when it is killed, so a session can stay
//! "working" forever; see [`ClaudeSession::is_stale`]).

use std::collections::VecDeque;
use std::time::{Duration, SystemTime};

use crate::protocol::{HookEvent, HookMessage, StatusLine, ToolCall, ToolResponse};
use crate::transcript::TranscriptUsage;

/// How long a working session may go without events before
/// [`ClaudeSession::is_stale`] calls it stale by default. Long builds and test
/// runs inside one tool call are silent too, so this is generous.
/// How much status history a session keeps for its activity strip.
pub const TIMELINE_KEPT: Duration = Duration::from_secs(2 * 3600);

/// Ties in [`ClaudeSession::activity_slots`] go to the higher rank.
const STATUS_BY_RANK: [Status; 4] = [Status::Ended, Status::Idle, Status::Working, Status::WaitingForInput];

fn rank(s: Status) -> usize {
    STATUS_BY_RANK.iter().position(|&x| x == s).unwrap_or(0)
}

pub const DEFAULT_STALE_AFTER: Duration = Duration::from_secs(15 * 60);

const MAX_SUBAGENTS: usize = 32;
const MAX_RUNNING_TOOLS: usize = 16;
const PROMPT_CHARS: usize = 120;
const ACTIVITY_CHARS: usize = 48;

/// What the session is doing, for the tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    /// Claude is working on a turn.
    Working,
    /// Claude is blocked on the user: a permission prompt, a question, a plan
    /// to approve, or an MCP elicitation.
    WaitingForInput,
    /// The turn is over; the prompt is waiting for the next message.
    #[default]
    Idle,
    /// The session ended.
    Ended,
}

impl Status {
    /// A one-character marker for tabs and the status bar.
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Working => "✳",
            Self::WaitingForInput => "●",
            Self::Idle => "○",
            Self::Ended => "✕",
        }
    }

    /// A short label: `working`, `needs input`, `idle`, `ended`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::WaitingForInput => "needs input",
            Self::Idle => "idle",
            Self::Ended => "ended",
        }
    }
}

/// A tool call in progress (or the last one).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolActivity {
    /// The tool's name, such as `Edit`.
    pub name: String,
    /// A short description, such as `Edit app.rs` or `Bash: cargo test`.
    pub description: String,
    pub tool_use_id: Option<String>,
    pub started_at: SystemTime,
}

/// One subagent started through the `Agent` (formerly `Task`) tool.
#[derive(Debug, Clone, PartialEq)]
pub struct Subagent {
    /// The subagent's id (`agent_id`), once SubagentStart or the tool's
    /// response has told us.
    pub agent_id: Option<String>,
    /// The `Agent` tool call that started it, if we saw it.
    pub tool_use_id: Option<String>,
    /// The task's short description.
    pub description: Option<String>,
    /// `Explore`, `Plan`, `general-purpose`, a custom agent's name, ...
    pub subagent_type: Option<String>,
    pub started_at: SystemTime,
    pub finished: bool,
    pub finished_at: Option<SystemTime>,
    /// Runs in the background: it outlives the tool call (and the turn).
    pub background: bool,
    /// What it is doing right now, such as `Grep TODO`.
    pub activity: Option<String>,
    pub updated_at: SystemTime,
}

impl Subagent {
    /// A label for the agents list: the description, else the type.
    pub fn label(&self) -> &str {
        self.description
            .as_deref()
            .or(self.subagent_type.as_deref())
            .unwrap_or("agent")
    }
}

/// The live state of one Claude Code session.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeSession {
    pub session_id: Option<String>,
    /// Status changes, oldest first, over the last [`TIMELINE_KEPT`]: what the
    /// side panel's activity strip is drawn from.
    pub timeline: VecDeque<(SystemTime, Status)>,
    /// The session's title, from `--name`/`/rename` or the status line.
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub transcript_path: Option<String>,
    /// The WSL distro Claude Code runs in, if any.
    pub wsl_distro: Option<String>,
    pub permission_mode: Option<String>,
    /// Claude was started with `--dangerously-skip-permissions` (it has been in
    /// `bypassPermissions`, even if Shift+Tab has since moved it to another mode).
    pub skip_permissions: bool,
    /// Model id, such as `claude-opus-5-5`.
    pub model_id: Option<String>,
    /// Model display name from the status line, such as `Opus`.
    pub model: Option<String>,
    pub status: Status,
    /// Why the session waits for input, such as `Permission: Bash`.
    pub attention: Option<String>,
    /// Main-conversation tool calls in progress, oldest first.
    pub running_tools: Vec<ToolActivity>,
    /// The last tool call that finished.
    pub last_tool: Option<ToolActivity>,
    pub subagents: Vec<Subagent>,
    /// Session cost from the status line.
    pub total_cost_usd: Option<f64>,
    /// Context use in percent: from the status line, else computed from
    /// transcript usage and the window size.
    pub context_percent: Option<f64>,
    /// Tokens in the context window.
    pub context_tokens: Option<u64>,
    pub context_window_size: Option<u64>,
    /// The last prompt, on one line and cut short.
    pub last_prompt: Option<String>,
    /// The last API error (StopFailure) or failed tool, cleared on the next prompt.
    pub last_error: Option<String>,
    /// Compaction is running.
    pub compacting: bool,
    pub started_at: SystemTime,
    /// When the last event arrived.
    pub updated_at: SystemTime,
    /// When `status` last changed.
    pub status_since: SystemTime,
    /// The model id came from a hook (start or switch) and the status line
    /// hasn't confirmed it yet, so a status line naming another model is old.
    model_from_hook: bool,
}

impl ClaudeSession {
    /// An empty session first seen at `now`.
    pub fn new(now: SystemTime) -> Self {
        Self {
            session_id: None,
            timeline: VecDeque::from([(now, Status::Idle)]),
            title: None,
            cwd: None,
            transcript_path: None,
            wsl_distro: None,
            permission_mode: None,
            skip_permissions: false,
            model_id: None,
            model: None,
            status: Status::Idle,
            attention: None,
            running_tools: Vec::new(),
            last_tool: None,
            subagents: Vec::new(),
            total_cost_usd: None,
            context_percent: None,
            context_tokens: None,
            context_window_size: None,
            last_prompt: None,
            last_error: None,
            compacting: false,
            started_at: now,
            updated_at: now,
            status_since: now,
            model_from_hook: false,
        }
    }

    /// A session built from its first message.
    pub fn from_message(msg: &HookMessage, now: SystemTime) -> Self {
        let mut session = Self::new(now);
        session.apply(msg, now);
        session
    }

    /// Updates the session with one hook message received at `now`.
    ///
    /// A message for a different `session_id` (after `/clear`, `/resume` or a
    /// restart) starts the session over, keeping only the model and location.
    pub fn apply(&mut self, msg: &HookMessage, now: SystemTime) {
        let new_session = match (&self.session_id, &msg.session_id) {
            (Some(old), Some(new)) => old != new,
            _ => false,
        };
        if new_session || (self.status == Status::Ended && msg.event != HookEvent::StatusLine) {
            let mut fresh = Self::new(now);
            fresh.model_id = self.model_id.take();
            fresh.model = self.model.take();
            fresh.wsl_distro = self.wsl_distro.take();
            fresh.cwd = self.cwd.take();
            fresh.context_window_size = self.context_window_size;
            // `/clear` keeps the process and its flags; an ended one doesn't.
            fresh.skip_permissions = self.skip_permissions && self.status != Status::Ended;
            // The activity strip runs on across `/clear`: it's the same tab working.
            fresh.timeline = std::mem::take(&mut self.timeline);
            *self = fresh;
        }

        self.updated_at = now;
        set_if_some(&mut self.session_id, &msg.session_id);
        set_if_some(&mut self.cwd, &msg.cwd);
        set_if_some(&mut self.transcript_path, &msg.transcript_path);
        set_if_some(&mut self.wsl_distro, &msg.wsl_distro);
        set_if_some(&mut self.permission_mode, &msg.permission_mode);
        self.skip_permissions |= self.permission_mode.as_deref() == Some("bypassPermissions");
        if let Some(sl) = &msg.statusline {
            self.apply_statusline(sl);
        }
        if let Some(usage) = &msg.usage {
            self.apply_usage(usage);
        }

        // Tool events fired inside a subagent describe that subagent.
        let sub = msg.agent_id.as_deref().and_then(|id| {
            self.subagents
                .iter()
                .position(|s| s.agent_id.as_deref() == Some(id))
        });

        match &msg.event {
            HookEvent::SessionStart {
                source,
                model,
                session_title,
            } => {
                if let Some(model) = model {
                    self.set_model_from_hook(model);
                }
                set_if_some(&mut self.title, session_title);
                if source.as_deref() == Some("compact") {
                    self.compacting = false;
                } else {
                    self.set_status(Status::Idle, now);
                }
            }
            HookEvent::SessionEnd { .. } => {
                self.running_tools.clear();
                self.attention = None;
                self.compacting = false;
                for agent in &mut self.subagents {
                    agent.finish(now);
                }
                self.set_status(Status::Ended, now);
            }
            HookEvent::UserPromptSubmit { prompt } => {
                self.last_prompt = Some(one_line(prompt, PROMPT_CHARS)).filter(|p| !p.is_empty());
                self.last_error = None;
                self.attention = None;
                self.running_tools.clear();
                self.set_status(Status::Working, now);
            }
            HookEvent::PreToolUse(call) => match sub {
                Some(i) => {
                    let cwd = self.cwd.clone();
                    let agent = &mut self.subagents[i];
                    agent.activity = Some(describe_tool(call, cwd.as_deref()));
                    agent.updated_at = now;
                    self.resume_working(now);
                }
                None => self.pre_tool_use(call, now),
            },
            HookEvent::PermissionRequest(call) => {
                self.attention = Some(format!("Permission: {}", short_tool_name(&call.tool_name)));
                self.set_status(Status::WaitingForInput, now);
            }
            HookEvent::PostToolUse { call, response } => {
                match sub {
                    Some(i) => self.subagents[i].activity = None,
                    None => self.post_tool_use(call, response.as_ref(), now),
                }
                self.resume_working(now);
            }
            HookEvent::PostToolUseFailure {
                call,
                error,
                is_interrupt,
            } => {
                match sub {
                    Some(i) => self.subagents[i].activity = None,
                    None => {
                        self.post_tool_use(call, None, now);
                        if !is_interrupt {
                            self.last_error = error.as_deref().map(|e| one_line(e, 80));
                        }
                    }
                }
                self.resume_working(now);
            }
            HookEvent::Notification {
                notification_type,
                message,
                ..
            } => match notification_type.as_deref() {
                Some("permission_prompt") => {
                    if self.status != Status::WaitingForInput || self.attention.is_none() {
                        self.attention = Some(
                            message
                                .as_deref()
                                .map_or_else(|| "Permission needed".into(), |m| one_line(m, 60)),
                        );
                    }
                    self.set_status(Status::WaitingForInput, now);
                }
                Some("elicitation_dialog" | "elicitation_url_dialog" | "agent_needs_input") => {
                    self.attention = message.as_deref().map(|m| one_line(m, 60));
                    self.set_status(Status::WaitingForInput, now);
                }
                Some("idle_prompt") => {
                    self.attention = None;
                    self.running_tools.clear();
                    self.set_status(Status::Idle, now);
                }
                _ => {}
            },
            HookEvent::SubagentStart => self.subagent_start(msg, now),
            HookEvent::SubagentStop { .. } => {
                // Unknown ids are Claude Code's internal agents (prompt
                // suggestions, /btw): ignore them.
                if let Some(i) = sub {
                    self.subagents[i].finish(now);
                }
            }
            HookEvent::Stop { .. } => {
                self.running_tools.clear();
                self.attention = None;
                self.compacting = false;
                // Foreground subagents can't outlive the turn.
                for agent in self.subagents.iter_mut().filter(|a| !a.background) {
                    agent.finish(now);
                }
                self.set_status(Status::Idle, now);
            }
            HookEvent::StopFailure { error, .. } => {
                self.running_tools.clear();
                self.attention = None;
                self.compacting = false;
                self.last_error = Some(error.clone().unwrap_or_else(|| "API error".into()));
                self.set_status(Status::Idle, now);
            }
            HookEvent::PreCompact { .. } => {
                self.compacting = true;
                if self.status != Status::WaitingForInput {
                    self.set_status(Status::Working, now);
                }
            }
            HookEvent::PostCompact { trigger } => {
                self.compacting = false;
                if trigger.as_deref() == Some("manual") {
                    self.set_status(Status::Idle, now);
                }
            }
            HookEvent::PostModelSwitch { to_model, .. } => {
                if let Some(model) = to_model {
                    self.set_model_from_hook(model);
                }
            }
            HookEvent::CwdChanged { new_cwd } => set_if_some(&mut self.cwd, new_cwd),
            HookEvent::Interrupt { .. } | HookEvent::StatusLine | HookEvent::Other { .. } => {}
        }

        self.prune_subagents();
    }

    /// The main conversation's current tool call: the newest one running.
    pub fn current_tool(&self) -> Option<&ToolActivity> {
        self.running_tools.last()
    }

    /// Subagents that are still running.
    pub fn running_subagents(&self) -> impl DoubleEndedIterator<Item = &Subagent> {
        self.subagents.iter().filter(|a| !a.finished)
    }

    /// The model's display name: from the status line, else derived from the
    /// model id (`claude-opus-5-5` gives `Opus 5.5`).
    pub fn model_name(&self) -> Option<String> {
        self.model
            .clone()
            .or_else(|| self.model_id.as_deref().map(display_model))
    }

    /// What the session is doing, in a few words: the current tool, a running
    /// subagent, `compacting`, `thinking`, or why it waits.
    pub fn activity(&self) -> String {
        match self.status {
            Status::Working if self.compacting => "compacting".into(),
            Status::Working => {
                if let Some(tool) = self.current_tool() {
                    tool.description.clone()
                } else if let Some(activity) = self
                    .running_subagents()
                    .rev()
                    .find_map(|a| a.activity.clone())
                {
                    activity
                } else {
                    "thinking".into()
                }
            }
            Status::WaitingForInput => self
                .attention
                .clone()
                .unwrap_or_else(|| Status::WaitingForInput.label().into()),
            Status::Idle => match &self.last_error {
                Some(error) => format!("error: {error}"),
                None => Status::Idle.label().into(),
            },
            Status::Ended => Status::Ended.label().into(),
        }
    }

    /// A one-line summary for the status bar, such as
    /// `✳ Opus · Edit app.rs · 2 agents · $0.42 · 37% ctx`.
    pub fn summary(&self) -> String {
        let model = self.model_name().unwrap_or_else(|| "Claude".into());
        let mut parts = vec![format!("{} {model}", self.status.glyph()), self.activity()];
        match self.running_subagents().count() {
            0 => {}
            1 => parts.push("1 agent".into()),
            n => parts.push(format!("{n} agents")),
        }
        if let Some(cost) = self.total_cost_usd {
            parts.push(format!("${cost:.2}"));
        }
        if let Some(pct) = self.context_percent {
            parts.push(format!("{}% ctx", pct.round() as i64));
        }
        parts.join(" · ")
    }

    /// Claude is busy or needs the user: the tab should show it.
    pub fn is_active(&self) -> bool {
        matches!(self.status, Status::Working | Status::WaitingForInput)
    }

    /// How long since the last event.
    pub fn quiet_for(&self, now: SystemTime) -> Duration {
        now.duration_since(self.updated_at).unwrap_or_default()
    }

    /// The session claims to be working but nothing has happened for longer
    /// than `after` ([`DEFAULT_STALE_AFTER`] is a reasonable choice). It was
    /// probably interrupted (Esc fires no hook) or killed. Waiting for input
    /// is never stale: the user may simply be away.
    pub fn is_stale(&self, now: SystemTime, after: Duration) -> bool {
        self.status == Status::Working && self.quiet_for(now) > after
    }

    fn set_status(&mut self, status: Status, now: SystemTime) {
        if self.status != status {
            self.status = status;
            self.status_since = now;
            self.timeline.push_back((now, status));
            // Keep one change from before the window: it says how the window starts.
            let cutoff = now.checked_sub(TIMELINE_KEPT).unwrap_or(SystemTime::UNIX_EPOCH);
            while self.timeline.len() > 1 && self.timeline[1].0 <= cutoff {
                self.timeline.pop_front();
            }
        }
    }

    /// The last `span` in `n` equal slots, oldest first: the status that took up
    /// most of each slot, or `None` for time before nterm saw the session.
    /// Needing you outweighs working, and working outweighs idle, at equal time.
    pub fn activity_slots(&self, now: SystemTime, span: Duration, n: usize) -> Vec<Option<Status>> {
        let start = now.checked_sub(span).unwrap_or(SystemTime::UNIX_EPOCH);
        let slot = span / n.max(1) as u32;
        (0..n)
            .map(|i| {
                let (a, b) = (start + slot * i as u32, start + slot * (i as u32 + 1));
                let mut time = [Duration::ZERO; 4];
                for (j, &(at, status)) in self.timeline.iter().enumerate() {
                    let until = self.timeline.get(j + 1).map_or(now, |(t, _)| *t);
                    let (from, to) = (at.max(a), until.min(b));
                    if let Ok(d) = to.duration_since(from) {
                        time[rank(status)] += d;
                    }
                }
                let best = (0..4).max_by_key(|&r| time[r])?;
                (time[best] > Duration::ZERO).then_some(STATUS_BY_RANK[best])
            })
            .collect()
    }

    /// The share of the last `span` (of the part nterm saw) spent working, 0–1.
    pub fn busy_share(&self, now: SystemTime, span: Duration) -> f32 {
        let start = now.checked_sub(span).unwrap_or(SystemTime::UNIX_EPOCH);
        let (mut busy, mut seen) = (Duration::ZERO, Duration::ZERO);
        for (j, &(at, status)) in self.timeline.iter().enumerate() {
            let until = self.timeline.get(j + 1).map_or(now, |(t, _)| *t);
            if let Ok(d) = until.duration_since(at.max(start)) {
                seen += d;
                if status == Status::Working {
                    busy += d;
                }
            }
        }
        if seen.is_zero() { 0.0 } else { busy.as_secs_f32() / seen.as_secs_f32() }
    }

    /// Any tool activity means Claude is working again, even after a
    /// permission prompt (which fires no event when answered).
    fn resume_working(&mut self, now: SystemTime) {
        if matches!(self.status, Status::WaitingForInput | Status::Idle) {
            self.attention = None;
        }
        if self.status != Status::Ended {
            self.set_status(Status::Working, now);
        }
    }

    fn pre_tool_use(&mut self, call: &ToolCall, now: SystemTime) {
        if call.is_agent() {
            self.subagents.push(Subagent {
                agent_id: None,
                tool_use_id: call.tool_use_id.clone(),
                description: call.input_str("description").map(str::to_owned),
                subagent_type: call.input_str("subagent_type").map(str::to_owned),
                started_at: now,
                finished: false,
                finished_at: None,
                background: call
                    .tool_input
                    .get("run_in_background")
                    .and_then(|v| v.as_bool())
                    == Some(true),
                activity: None,
                updated_at: now,
            });
        }

        if self.running_tools.len() >= MAX_RUNNING_TOOLS {
            self.running_tools.remove(0);
        }
        self.running_tools.push(ToolActivity {
            name: call.tool_name.clone(),
            description: describe_tool(call, self.cwd.as_deref()),
            tool_use_id: call.tool_use_id.clone(),
            started_at: now,
        });

        match call.tool_name.as_str() {
            "AskUserQuestion" => {
                self.attention = Some("Question".into());
                self.set_status(Status::WaitingForInput, now);
            }
            "ExitPlanMode" => {
                self.attention = Some("Plan approval".into());
                self.set_status(Status::WaitingForInput, now);
            }
            _ => self.resume_working(now),
        }
    }

    fn post_tool_use(&mut self, call: &ToolCall, response: Option<&ToolResponse>, now: SystemTime) {
        let position = match &call.tool_use_id {
            Some(id) => self
                .running_tools
                .iter()
                .position(|t| t.tool_use_id.as_ref() == Some(id)),
            None => self
                .running_tools
                .iter()
                .rposition(|t| t.name == call.tool_name),
        };
        if let Some(i) = position {
            self.last_tool = Some(self.running_tools.remove(i));
        }

        if call.is_agent() {
            let agent = self
                .subagents
                .iter_mut()
                .find(|a| a.tool_use_id.is_some() && a.tool_use_id == call.tool_use_id);
            if let Some(agent) = agent {
                if let Some(id) = response.and_then(|r| r.agent_id.clone()) {
                    agent.agent_id.get_or_insert(id);
                }
                if response.and_then(|r| r.status.as_deref()) == Some("async_launched") {
                    agent.background = true;
                } else {
                    agent.finish(now);
                }
            }
        }
    }

    fn subagent_start(&mut self, msg: &HookMessage, now: SystemTime) {
        let Some(id) = msg.agent_id.clone() else {
            return;
        };
        let kind = msg.agent_type.as_deref();
        // A resumed subagent.
        if let Some(agent) = self
            .subagents
            .iter_mut()
            .find(|a| a.agent_id.as_deref() == Some(id.as_str()))
        {
            agent.finished = false;
            agent.finished_at = None;
            agent.updated_at = now;
            return;
        }
        // The oldest Agent call of this type still waiting for its id.
        let pending = self.subagents.iter_mut().find(|a| {
            a.agent_id.is_none()
                && !a.finished
                && a.subagent_type.as_deref().unwrap_or("general-purpose")
                    == kind.unwrap_or("general-purpose")
        });
        match pending {
            Some(agent) => {
                agent.agent_id = Some(id);
                agent.updated_at = now;
            }
            None => self.subagents.push(Subagent {
                agent_id: Some(id),
                tool_use_id: None,
                description: None,
                subagent_type: kind.map(str::to_owned),
                started_at: now,
                finished: false,
                finished_at: None,
                background: false,
                activity: None,
                updated_at: now,
            }),
        }
    }

    fn prune_subagents(&mut self) {
        while self.subagents.len() > MAX_SUBAGENTS {
            match self.subagents.iter().position(|a| a.finished) {
                Some(i) => self.subagents.remove(i),
                None => self.subagents.remove(0),
            };
        }
    }

    fn set_model_from_hook(&mut self, id: &str) {
        if self
            .model_id
            .as_deref()
            .is_some_and(|old| same_model(old, id))
        {
            return;
        }
        self.model_id = Some(id.to_owned());
        self.model = None;
        self.model_from_hook = true;
    }

    fn apply_statusline(&mut self, sl: &StatusLine) {
        if let Some(model) = &sl.model {
            let id = model.id.as_deref();
            let agrees = match (id, self.model_id.as_deref()) {
                (Some(new), Some(old)) => same_model(new, old),
                _ => true,
            };
            if agrees || !self.model_from_hook {
                if let Some(id) = id {
                    self.model_id = Some(id.to_owned());
                }
                if model.display_name.is_some() {
                    self.model = model.display_name.clone();
                }
                self.model_from_hook = false;
            }
        }
        if let Some(cost) = sl.cost.as_ref().and_then(|c| c.total_cost_usd) {
            self.total_cost_usd = Some(cost);
        }
        if let Some(cw) = &sl.context_window {
            set_if_some(&mut self.context_window_size, &cw.context_window_size);
            set_if_some(&mut self.context_tokens, &cw.total_input_tokens);
            set_if_some(&mut self.context_percent, &cw.used_percentage);
        }
        set_if_some(&mut self.title, &sl.session_name);
    }

    fn apply_usage(&mut self, usage: &TranscriptUsage) {
        if self.model_id.is_none() {
            self.model_id = usage.model.clone();
        }
        let tokens = usage.context_tokens();
        self.context_tokens = Some(tokens);
        if let Some(size) = self.context_window_size.filter(|&s| s > 0) {
            self.context_percent = Some(tokens as f64 * 100.0 / size as f64);
        }
    }
}

impl Subagent {
    fn finish(&mut self, now: SystemTime) {
        if !self.finished {
            self.finished = true;
            self.finished_at = Some(now);
            self.activity = None;
            self.updated_at = now;
        }
    }
}

fn set_if_some<T: Clone>(slot: &mut Option<T>, value: &Option<T>) {
    if let Some(v) = value {
        *slot = Some(v.clone());
    }
}

/// Model ids name the same model if one extends the other
/// (`claude-opus-5` and `claude-opus-5-20261001`, `claude-opus-5[1m]`).
fn same_model(a: &str, b: &str) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// A display name for a model id: `claude-opus-5-5` gives `Opus 5.5`,
/// `claude-3-5-haiku-20241022` gives `Haiku 3.5`. Ids without a known family
/// come back unchanged.
pub fn display_model(id: &str) -> String {
    let base = id.split('[').next().unwrap_or(id).to_ascii_lowercase();
    let tokens: Vec<&str> = base.split(['-', '.', '_', '/', '@']).collect();
    let Some(family) = tokens
        .iter()
        .find(|t| matches!(**t, "opus" | "sonnet" | "haiku" | "fable"))
    else {
        return id.to_owned();
    };
    let version: Vec<&str> = tokens
        .iter()
        .copied()
        .filter(|t| (1..=2).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    let mut name = family[..1].to_ascii_uppercase() + &family[1..];
    if !version.is_empty() {
        name.push(' ');
        name.push_str(&version.join("."));
    }
    name
}

/// A short description of a tool call: `Edit src/app.rs`, `Bash: cargo test`,
/// `Grep TODO`, `Explore: Find API endpoints`. File paths are shown relative
/// to `cwd` when inside it, else by file name.
pub fn describe_tool(call: &ToolCall, cwd: Option<&str>) -> String {
    let input = |key: &str| call.input_str(key).filter(|s| !s.trim().is_empty());
    let name = call.tool_name.as_str();
    let text = match name {
        "Bash" | "PowerShell" => match input("command").or(input("description")) {
            Some(cmd) => format!("{name}: {}", one_line(cmd, usize::MAX)),
            None => name.to_owned(),
        },
        "Edit" | "MultiEdit" | "Write" | "Read" | "NotebookEdit" => {
            match input("file_path").or(input("notebook_path")) {
                Some(path) => format!("{name} {}", short_path(path, cwd)),
                None => name.to_owned(),
            }
        }
        "Glob" | "Grep" => match input("pattern") {
            Some(pattern) => format!("{name} {pattern}"),
            None => name.to_owned(),
        },
        "WebFetch" => match input("url") {
            Some(url) => format!("Fetch {}", url_host(url)),
            None => name.to_owned(),
        },
        "WebSearch" => match input("query") {
            Some(query) => format!("Search {query}"),
            None => name.to_owned(),
        },
        "Agent" | "Task" => {
            let kind = input("subagent_type").unwrap_or("Agent");
            match input("description") {
                Some(desc) => format!("{kind}: {desc}"),
                None => kind.to_owned(),
            }
        }
        "Skill" => match input("skill") {
            Some(skill) => format!("Skill {skill}"),
            None => name.to_owned(),
        },
        "TodoWrite" => "Update todos".to_owned(),
        "AskUserQuestion" => "Question".to_owned(),
        "ExitPlanMode" => "Plan ready".to_owned(),
        _ => short_tool_name(name),
    };
    one_line(&text, ACTIVITY_CHARS)
}

/// `mcp__github__create_issue` gives `github: create_issue`; other names are
/// returned as they are.
fn short_tool_name(name: &str) -> String {
    match name
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
    {
        Some((server, tool)) => format!("{server}: {tool}"),
        None => name.to_owned(),
    }
}

fn short_path(path: &str, cwd: Option<&str>) -> String {
    let norm = |p: &str| p.replace('\\', "/");
    let path_n = norm(path);
    if let Some(cwd) = cwd.map(norm) {
        let cwd = cwd.trim_end_matches('/');
        if let Some(rel) = path_n.strip_prefix(cwd).and_then(|r| r.strip_prefix('/'))
            && !rel.is_empty()
        {
            return rel.to_owned();
        }
    }
    path_n.rsplit('/').next().unwrap_or(&path_n).to_owned()
}

fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// Collapses whitespace to single spaces and cuts to `max` chars with `…`.
fn one_line(text: &str, max: usize) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.chars().count() > max {
        let mut cut: String = out.chars().take(max.saturating_sub(1)).collect();
        cut.truncate(cut.trim_end().len());
        cut.push('…');
        cut
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::parse_json;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + secs)
    }

    fn feed(session: &mut ClaudeSession, secs: u64, json: &str) {
        session.apply(&parse_json(json).unwrap(), at(secs));
    }

    #[test]
    fn activity_slots_show_what_took_most_of_each_slot() {
        use Status::*;
        let mut s = ClaudeSession::new(at(0));
        s.set_status(Working, at(60));
        s.set_status(WaitingForInput, at(170));
        s.set_status(Working, at(200));
        s.set_status(Idle, at(320));
        // 0–60 idle, 60–170 working, 170–200 waiting, 200–320 working, 320– idle.
        let slots = s.activity_slots(at(360), Duration::from_secs(360), 6);
        assert_eq!(slots, [Some(Idle), Some(Working), Some(Working), Some(Working), Some(Working), Some(Idle)]);
        // Before the session started there's nothing to show.
        let slots = s.activity_slots(at(360), Duration::from_secs(720), 4);
        assert_eq!(slots[..2], [None, None]);
        // 110 + 120 of the 360 s working.
        assert!((s.busy_share(at(360), Duration::from_secs(360)) - 230.0 / 360.0).abs() < 0.01);
    }

    #[test]
    fn needing_you_wins_a_tied_slot() {
        let mut s = ClaudeSession::new(at(0));
        s.set_status(Status::Working, at(0));
        s.set_status(Status::WaitingForInput, at(30));
        assert_eq!(s.activity_slots(at(60), Duration::from_secs(60), 1), [Some(Status::WaitingForInput)]);
    }

    #[test]
    fn timeline_forgets_old_changes_but_survives_clear() {
        let mut s = ClaudeSession::new(at(0));
        for i in 1..=100u64 {
            s.set_status(if i % 2 == 0 { Status::Idle } else { Status::Working }, at(i * 600));
        }
        let kept = TIMELINE_KEPT.as_secs() / 600 + 1;
        assert_eq!(s.timeline.len() as u64, kept);
        feed(&mut s, 60_001, r#"{"session_id":"a","hook_event_name":"UserPromptSubmit","prompt":"hi"}"#);
        feed(&mut s, 60_002, r#"{"session_id":"b","hook_event_name":"UserPromptSubmit","prompt":"after clear"}"#);
        assert!(s.timeline.len() as u64 >= kept);
    }

    #[test]
    fn remembers_skip_permissions_across_mode_changes() {
        let mut s = ClaudeSession::new(at(0));
        feed(&mut s, 0, r#"{"session_id":"s1","hook_event_name":"SessionStart","permission_mode":"bypassPermissions"}"#);
        feed(&mut s, 1, r#"{"session_id":"s1","hook_event_name":"UserPromptSubmit","prompt":"x","permission_mode":"plan"}"#);
        assert_eq!(s.permission_mode.as_deref(), Some("plan"));
        assert!(s.skip_permissions);
        // `/clear`: same process, same flags.
        feed(&mut s, 2, r#"{"session_id":"s2","hook_event_name":"SessionStart","permission_mode":"default"}"#);
        assert!(s.skip_permissions);
        // A new claude after this one ended may not have them.
        feed(&mut s, 3, r#"{"session_id":"s2","hook_event_name":"SessionEnd","reason":"prompt_input_exit"}"#);
        feed(&mut s, 4, r#"{"session_id":"s3","hook_event_name":"SessionStart","permission_mode":"default"}"#);
        assert!(!s.skip_permissions);
    }

    #[test]
    fn walk_through() {
        let mut s = ClaudeSession::new(at(0));
        feed(
            &mut s,
            0,
            r#"{"session_id":"s1","cwd":"/home/u/nterm","hook_event_name":"SessionStart","source":"startup","model":"claude-opus-5-5"}"#,
        );
        assert_eq!(s.status, Status::Idle);
        assert_eq!(s.model_name().as_deref(), Some("Opus 5.5"));
        assert!(!s.is_active());

        feed(
            &mut s,
            1,
            r#"{"session_id":"s1","hook_event_name":"UserPromptSubmit","prompt":"Refactor   the app\nand run tests"}"#,
        );
        assert_eq!(s.status, Status::Working);
        assert_eq!(
            s.last_prompt.as_deref(),
            Some("Refactor the app and run tests")
        );
        assert_eq!(s.summary(), "✳ Opus 5.5 · thinking");

        feed(
            &mut s,
            2,
            r#"{"session_id":"s1","hook_event_name":"PreToolUse","tool_name":"Edit","tool_use_id":"t1",
            "tool_input":{"file_path":"/home/u/nterm/src/app.rs"},
            "statusline":{"model":{"id":"claude-opus-5-5","display_name":"Opus"},"cost":{"total_cost_usd":0.4167},
              "context_window":{"used_percentage":37.4,"context_window_size":200000,"total_input_tokens":74800}}}"#,
        );
        assert_eq!(s.current_tool().unwrap().description, "Edit src/app.rs");
        assert_eq!(s.summary(), "✳ Opus · Edit src/app.rs · $0.42 · 37% ctx");

        feed(
            &mut s,
            3,
            r#"{"session_id":"s1","hook_event_name":"PostToolUse","tool_name":"Edit","tool_use_id":"t1","tool_input":{}}"#,
        );
        assert!(s.current_tool().is_none());
        assert_eq!(s.last_tool.as_ref().unwrap().name, "Edit");

        // Two subagents: one foreground, one in the background.
        feed(
            &mut s,
            4,
            r#"{"session_id":"s1","hook_event_name":"PreToolUse","tool_name":"Agent","tool_use_id":"t2",
            "tool_input":{"description":"Find API endpoints","subagent_type":"Explore"}}"#,
        );
        feed(
            &mut s,
            4,
            r#"{"session_id":"s1","hook_event_name":"PreToolUse","tool_name":"Agent","tool_use_id":"t3",
            "tool_input":{"description":"Review the diff","subagent_type":"general-purpose","run_in_background":true}}"#,
        );
        feed(
            &mut s,
            5,
            r#"{"session_id":"s1","hook_event_name":"SubagentStart","agent_id":"a-explore","agent_type":"Explore"}"#,
        );
        feed(
            &mut s,
            5,
            r#"{"session_id":"s1","hook_event_name":"SubagentStart","agent_id":"a-review","agent_type":"general-purpose"}"#,
        );
        assert_eq!(s.running_subagents().count(), 2);
        assert_eq!(s.subagents[0].agent_id.as_deref(), Some("a-explore"));
        assert_eq!(s.subagents[1].agent_id.as_deref(), Some("a-review"));

        // A tool call inside a subagent updates that subagent, not the main tool.
        feed(
            &mut s,
            6,
            r#"{"session_id":"s1","agent_id":"a-explore","agent_type":"Explore","hook_event_name":"PreToolUse",
            "tool_name":"Grep","tool_use_id":"t4","tool_input":{"pattern":"fn route"}}"#,
        );
        assert_eq!(s.subagents[0].activity.as_deref(), Some("Grep fn route"));
        assert_eq!(
            s.current_tool().unwrap().description,
            "general-purpose: Review the diff"
        );
        assert_eq!(
            s.summary(),
            "✳ Opus · general-purpose: Review the diff · 2 agents · $0.42 · 37% ctx"
        );

        // The background launch returns at once; the agent keeps running.
        feed(
            &mut s,
            7,
            r#"{"session_id":"s1","hook_event_name":"PostToolUse","tool_name":"Agent","tool_use_id":"t3",
            "tool_input":{},"tool_response":{"status":"async_launched","agentId":"a-review"}}"#,
        );
        assert!(s.subagents[1].background && !s.subagents[1].finished);

        feed(
            &mut s,
            8,
            r#"{"session_id":"s1","hook_event_name":"SubagentStop","agent_id":"a-explore","agent_type":"Explore"}"#,
        );
        assert!(s.subagents[0].finished);
        assert_eq!(s.subagents[0].finished_at, Some(at(8)));
        feed(
            &mut s,
            8,
            r#"{"session_id":"s1","hook_event_name":"PostToolUse","tool_name":"Agent","tool_use_id":"t2",
            "tool_input":{},"tool_response":{"status":"completed","agentId":"a-explore"}}"#,
        );
        assert_eq!(s.running_subagents().count(), 1);

        // An internal agent's SubagentStop is ignored.
        feed(
            &mut s,
            8,
            r#"{"session_id":"s1","hook_event_name":"SubagentStop","agent_id":"internal","agent_type":""}"#,
        );
        assert_eq!(s.subagents.len(), 2);

        // Permission prompt, then the tool runs.
        feed(
            &mut s,
            9,
            r#"{"session_id":"s1","hook_event_name":"PreToolUse","tool_name":"Bash","tool_use_id":"t5",
            "tool_input":{"command":"cargo test --workspace","description":"Run tests"}}"#,
        );
        feed(
            &mut s,
            9,
            r#"{"session_id":"s1","hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{"command":"cargo test"}}"#,
        );
        assert_eq!(s.status, Status::WaitingForInput);
        assert_eq!(
            s.summary(),
            "● Opus · Permission: Bash · 1 agent · $0.42 · 37% ctx"
        );
        feed(
            &mut s,
            15,
            r#"{"session_id":"s1","hook_event_name":"Notification","message":"Claude needs your permission to use Bash","notification_type":"permission_prompt"}"#,
        );
        assert_eq!(s.attention.as_deref(), Some("Permission: Bash"));
        feed(
            &mut s,
            20,
            r#"{"session_id":"s1","hook_event_name":"PostToolUse","tool_name":"Bash","tool_use_id":"t5","tool_input":{}}"#,
        );
        assert_eq!(s.status, Status::Working);
        assert_eq!(s.status_since, at(20));

        // The turn ends; the background agent is still running.
        feed(
            &mut s,
            30,
            r#"{"session_id":"s1","hook_event_name":"Stop","stop_hook_active":false,
            "statusline":{"model":{"id":"claude-opus-5-5","display_name":"Opus"},"cost":{"total_cost_usd":0.9},"context_window":{"used_percentage":41}}}"#,
        );
        assert_eq!(s.status, Status::Idle);
        assert_eq!(s.summary(), "○ Opus · idle · 1 agent · $0.90 · 41% ctx");
        feed(
            &mut s,
            40,
            r#"{"session_id":"s1","hook_event_name":"SubagentStop","agent_id":"a-review","agent_type":"general-purpose"}"#,
        );
        assert_eq!(s.running_subagents().count(), 0);

        feed(
            &mut s,
            50,
            r#"{"session_id":"s1","hook_event_name":"SessionEnd","reason":"prompt_input_exit"}"#,
        );
        assert_eq!(s.status, Status::Ended);
        assert!(!s.is_active());
    }

    #[test]
    fn questions_errors_and_staleness() {
        let mut s = ClaudeSession::new(at(0));
        feed(
            &mut s,
            0,
            r#"{"session_id":"s1","hook_event_name":"UserPromptSubmit","prompt":"go"}"#,
        );
        feed(
            &mut s,
            1,
            r#"{"session_id":"s1","hook_event_name":"PreToolUse","tool_name":"AskUserQuestion","tool_use_id":"q","tool_input":{}}"#,
        );
        assert_eq!(s.status, Status::WaitingForInput);
        assert_eq!(s.activity(), "Question");
        feed(
            &mut s,
            2,
            r#"{"session_id":"s1","hook_event_name":"PostToolUse","tool_name":"AskUserQuestion","tool_use_id":"q","tool_input":{}}"#,
        );
        assert_eq!(s.status, Status::Working);

        assert!(!s.is_stale(at(60), DEFAULT_STALE_AFTER));
        assert!(s.is_stale(at(2 + 16 * 60), DEFAULT_STALE_AFTER));

        feed(
            &mut s,
            3,
            r#"{"session_id":"s1","hook_event_name":"StopFailure","error":"rate_limit"}"#,
        );
        assert_eq!(s.status, Status::Idle);
        assert_eq!(s.activity(), "error: rate_limit");
        assert!(!s.is_stale(at(10_000), DEFAULT_STALE_AFTER));
    }

    #[test]
    fn new_session_resets_and_model_switch() {
        let mut s = ClaudeSession::new(at(0));
        feed(
            &mut s,
            0,
            r#"{"session_id":"s1","hook_event_name":"UserPromptSubmit","prompt":"go",
            "statusline":{"model":{"id":"claude-sonnet-5","display_name":"Sonnet"},"cost":{"total_cost_usd":1.5}}}"#,
        );
        feed(
            &mut s,
            1,
            r#"{"session_id":"s1","hook_event_name":"PostModelSwitch","from_model":"claude-sonnet-5","to_model":"claude-opus-5"}"#,
        );
        assert_eq!(s.model_name().as_deref(), Some("Opus 5"));
        // An old snapshot still naming Sonnet doesn't win.
        feed(
            &mut s,
            2,
            r#"{"session_id":"s1","hook_event_name":"PreToolUse","tool_name":"Read","tool_input":{"file_path":"C:\\proj\\README.md"},
            "statusline":{"model":{"id":"claude-sonnet-5","display_name":"Sonnet"}}}"#,
        );
        assert_eq!(s.model_name().as_deref(), Some("Opus 5"));
        assert_eq!(s.current_tool().unwrap().description, "Read README.md");
        feed(
            &mut s,
            3,
            r#"{"session_id":"s1","hook_event_name":"Stop","statusline":{"model":{"id":"claude-opus-5","display_name":"Opus"}}}"#,
        );
        assert_eq!(s.model_name().as_deref(), Some("Opus"));

        // /clear: a new session id starts over, keeping the model.
        feed(
            &mut s,
            4,
            r#"{"session_id":"s2","hook_event_name":"SessionStart","source":"clear"}"#,
        );
        assert_eq!(s.session_id.as_deref(), Some("s2"));
        assert_eq!(s.total_cost_usd, None);
        assert_eq!(s.model_name().as_deref(), Some("Opus"));
        assert_eq!(s.started_at, at(4));
    }

    #[test]
    fn usage_fallback() {
        let mut s = ClaudeSession::new(at(0));
        feed(
            &mut s,
            0,
            r#"{"session_id":"s1","hook_event_name":"Stop",
            "usage":{"model":"claude-opus-5-5","input_tokens":10,"output_tokens":5,"cache_creation_input_tokens":990,"cache_read_input_tokens":49000}}"#,
        );
        assert_eq!(s.context_tokens, Some(50_000));
        assert_eq!(s.context_percent, None);
        assert_eq!(s.model_name().as_deref(), Some("Opus 5.5"));
        s.context_window_size = Some(200_000);
        feed(
            &mut s,
            1,
            r#"{"session_id":"s1","hook_event_name":"Stop",
            "usage":{"input_tokens":10,"cache_read_input_tokens":99990}}"#,
        );
        assert_eq!(s.context_percent, Some(50.0));
    }

    #[test]
    fn descriptions() {
        let call = |name: &str, input: &str| ToolCall {
            tool_name: name.into(),
            tool_use_id: None,
            tool_input: serde_json::from_str(input).unwrap(),
        };
        let cwd = Some("/home/u/p");
        assert_eq!(
            describe_tool(&call("Bash", r#"{"command":"cargo test\n  --all"}"#), cwd),
            "Bash: cargo test --all"
        );
        assert_eq!(
            describe_tool(&call("Write", r#"{"file_path":"/etc/hosts"}"#), cwd),
            "Write hosts"
        );
        assert_eq!(
            describe_tool(
                &call("WebFetch", r#"{"url":"https://docs.rs/serde/latest"}"#),
                cwd
            ),
            "Fetch docs.rs"
        );
        assert_eq!(
            describe_tool(&call("WebSearch", r#"{"query":"rust osc"}"#), cwd),
            "Search rust osc"
        );
        assert_eq!(
            describe_tool(&call("mcp__github__create_issue", "{}"), cwd),
            "github: create_issue"
        );
        assert_eq!(
            describe_tool(&call("Task", r#"{"description":"Look"}"#), cwd),
            "Agent: Look"
        );
        let long = describe_tool(
            &call("Bash", &format!(r#"{{"command":"{}"}}"#, "x".repeat(100))),
            cwd,
        );
        assert_eq!(long.chars().count(), ACTIVITY_CHARS);
        assert!(long.ends_with('…'));

        assert_eq!(display_model("claude-3-5-haiku-20241022"), "Haiku 3.5");
        assert_eq!(display_model("claude-sonnet-4-5-20250929"), "Sonnet 4.5");
        assert_eq!(display_model("claude-opus-4-1[1m]"), "Opus 4.1");
        assert_eq!(display_model("gpt-x"), "gpt-x");
    }
}
