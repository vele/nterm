//! A model of one Claude Code session, updated from hook messages.
//!
//! nterm keeps one [`ClaudeSession`] per pane and feeds it every
//! [`HookMessage`] decoded from that pane's output. The model never reads the
//! clock itself: callers pass `now`, which keeps it testable and lets the UI
//! decide when a session has been silent for too long (Claude Code fires no
//! hook when it is killed, and a long build is silent too; see
//! [`ClaudeSession::mark_quiet`]).
//!
//! The status follows from a few facts the events set: is a turn open, what is
//! the user asked for, and what still runs in the background. Events from
//! subagents describe those subagents and never the main conversation; all they
//! can do to its status is ask the user for something, or bring news of the
//! work it waits on.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::protocol::{
    BackgroundTask, HookEvent, HookMessage, PromptCache, Question, RateLimits, SessionCron, StatusLine, ToolCall, ToolResponse,
};
use crate::transcript::TranscriptUsage;

/// How much status history a session keeps for its activity strip.
pub const TIMELINE_KEPT: Duration = Duration::from_secs(2 * 3600);

/// Ties in [`ClaudeSession::activity_slots`] go to the higher rank.
const STATUS_BY_RANK: [Status; 5] = [Status::Ended, Status::Idle, Status::Background, Status::Working, Status::WaitingForInput];

fn rank(s: Status) -> usize {
    STATUS_BY_RANK.iter().position(|&x| x == s).unwrap_or(0)
}

/// How long a working session may go without events before
/// [`ClaudeSession::is_stale`] calls it stale by default. Long builds and test
/// runs inside one tool call are silent too, so this is generous.
pub const DEFAULT_STALE_AFTER: Duration = Duration::from_secs(15 * 60);

/// Finished subagents are forgotten beyond this many; running ones are kept.
const MAX_SUBAGENTS: usize = 32;
/// The hooks forward at most this many background tasks.
const MAX_TASKS: usize = 24;
/// The agent type of the agents a workflow starts.
const WORKFLOW_AGENT: &str = "workflow-subagent";
/// How prompts start that Claude Code sends itself when background work reports.
const REPORT_TAG: &str = "<task-notification>";
const MAX_RUNNING_TOOLS: usize = 16;
const PROMPT_CHARS: usize = 120;
const ACTIVITY_CHARS: usize = 48;
const RESULT_CHARS: usize = 200;

/// What the session is doing, for the tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    /// Claude is working on a turn.
    Working,
    /// Claude is blocked on the user: a permission prompt, a question, a plan
    /// to approve, or an MCP elicitation.
    WaitingForInput,
    /// The turn is over, but subagents or workflows it started still run, and
    /// Claude carries on when they report.
    Background,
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
            Self::Working | Self::Background => "✳",
            Self::WaitingForInput => "●",
            Self::Idle => "○",
            Self::Ended => "✕",
        }
    }

    /// A short label: `working`, `needs input`, `waiting`, `idle`, `ended`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::WaitingForInput => "needs input",
            Self::Background => "waiting",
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
    /// The agent that started it, when that wasn't the main conversation.
    pub parent: Option<String>,
    /// The model id it runs on, from its own events.
    pub model: Option<String>,
    /// Its effort level, from its own events.
    pub effort: Option<String>,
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

    fn new(now: SystemTime) -> Self {
        Self {
            agent_id: None,
            tool_use_id: None,
            description: None,
            subagent_type: None,
            parent: None,
            model: None,
            effort: None,
            started_at: now,
            finished: false,
            finished_at: None,
            background: false,
            activity: None,
            updated_at: now,
        }
    }

    /// It's running (again).
    fn alive(&mut self, now: SystemTime) {
        self.finished = false;
        self.finished_at = None;
        self.updated_at = now;
    }
}

/// How far the session's workflows are. Claude Code doesn't say which workflow
/// an agent belongs to, so several running at once are counted together.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkflowProgress {
    /// The workflows' names, as far as they are known.
    pub names: Vec<String>,
    pub running: usize,
    pub done: usize,
}

impl WorkflowProgress {
    /// Such as `workflow docs-check: 3 running, 12 done`.
    pub fn label(&self) -> String {
        let mut out = String::from(if self.names.len() > 1 { "workflows" } else { "workflow" });
        if !self.names.is_empty() {
            out.push(' ');
            out.push_str(&self.names.join(", "));
        }
        let counts: Vec<String> =
            [(self.running, "running"), (self.done, "done")].iter().filter(|(n, _)| *n > 0).map(|(n, what)| format!("{n} {what}")).collect();
        out.push_str(": ");
        out.push_str(&if counts.is_empty() { "running".into() } else { counts.join(", ") });
        out
    }
}

/// Who asks the user for something.
#[derive(Debug, Clone, PartialEq)]
enum Asker {
    Main,
    Agent(String),
    /// Notifications don't say: the main conversation, or an agent in the
    /// background.
    Unknown,
}

impl Asker {
    /// `None` is the main conversation, as in an event's `agent_id`.
    fn new(agent: Option<&str>) -> Self {
        agent.map_or(Self::Main, |id| Self::Agent(id.to_owned()))
    }
}

/// Something the user is asked for: an answer, a plan's approval, a permission.
#[derive(Debug, Clone, PartialEq)]
struct Wait {
    asker: Asker,
    /// The tool call it's about; a bare notification has neither.
    tool: Option<String>,
    tool_use_id: Option<String>,
    /// Such as `Question` or `Permission: Bash`.
    label: String,
}

impl Wait {
    /// Whether the asker going on to another tool leaves this open. Only a
    /// question does: its own answer always follows. A permission prompt or a plan
    /// that you turned down ends without an event.
    fn outlasts_tools(&self) -> bool {
        self.tool.as_deref() == Some(ASK_TOOL)
    }
}

/// The tool that asks the user something.
const ASK_TOOL: &str = "AskUserQuestion";

/// What to call a tool that is itself a question to the user.
fn question_label(tool: Option<&str>) -> Option<&'static str> {
    match tool? {
        "AskUserQuestion" => Some("Question"),
        "ExitPlanMode" => Some("Plan approval"),
        _ => None,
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
    /// The effort level from the status line; see [`ClaudeSession::effort`].
    pub effort_level: Option<String>,
    pub fast_mode: bool,
    /// The plan's limits as this session last saw them, and when that was.
    pub rate_limits: Option<(RateLimits, SystemTime)>,
    pub prompt_cache: Option<PromptCache>,
    /// The version of the hooks that send this session's events
    /// ([`crate::install::HOOK_VERSION`] when current).
    pub hook_version: Option<u32>,
    pub status: Status,
    /// How long there had been no events when [`ClaudeSession::mark_quiet`]
    /// last found the session silent for too long.
    pub no_news: Option<Duration>,
    /// The last turn was interrupted.
    pub interrupted: bool,
    /// Why the session waits for input, such as `Permission: Bash`.
    pub attention: Option<String>,
    /// What Claude asks, while it waits for the answer.
    pub questions: Vec<Question>,
    /// Main-conversation tool calls in progress, oldest first.
    pub running_tools: Vec<ToolActivity>,
    /// The last tool call that finished.
    pub last_tool: Option<ToolActivity>,
    /// Subagents, oldest first, without those of workflows: see
    /// [`ClaudeSession::workflow`].
    pub subagents: Vec<Subagent>,
    /// The work in flight when Claude Code last listed it: shells, monitors,
    /// subagents, workflows. `None` until it has.
    pub background: Option<Vec<BackgroundTask>>,
    /// The wakeups the session had scheduled when its last turn ended.
    pub session_crons: Vec<SessionCron>,
    /// Session cost from the status line.
    pub total_cost_usd: Option<f64>,
    /// `total_cost_usd` when you sent your last prompt, as far as it's known;
    /// see [`ClaudeSession::cost_since_prompt`].
    cost_at_prompt: Option<f64>,
    /// Context use in percent: from the status line, else computed from
    /// transcript usage and the window size.
    pub context_percent: Option<f64>,
    /// Tokens in the context window.
    pub context_tokens: Option<u64>,
    pub context_window_size: Option<u64>,
    /// The last prompt, on one line and cut short.
    pub last_prompt: Option<String>,
    /// How Claude's answer to it starts, on one line.
    pub last_result: Option<String>,
    /// The last API error (StopFailure) or failed tool, cleared on the next prompt
    /// and when Claude answers.
    pub last_error: Option<String>,
    /// More about `last_error`, when Claude Code said more.
    pub error_details: Option<String>,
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
    /// The effort level of the main conversation's last event, for sessions
    /// without nterm's status line.
    turn_effort: Option<String>,
    /// A turn is under way.
    in_turn: bool,
    /// You sent a message while the turn was under way, and Claude hasn't seen it
    /// yet. No event says when it does: with the results of the running tools, or
    /// as a turn of its own when this one ends, also when you end it.
    queued: bool,
    /// The turn was cut short (interrupted, API error): the session is idle
    /// until the next one, whatever still runs in the background.
    halted: bool,
    /// Nothing was heard of the background work for too long: stop waiting for
    /// it until there's news.
    gave_up: bool,
    /// What the user is asked for, oldest first.
    waits: Vec<Wait>,
    /// Events so far about questions of the main conversation; see
    /// [`ClaudeSession::open_question`].
    question_events: u64,
    /// The agents of the workflows in flight, and whether each still runs.
    workflow_agents: BTreeMap<String, bool>,
    /// Those workflows are over: the next workflow agent starts a new count.
    workflow_over: bool,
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
            effort_level: None,
            fast_mode: false,
            rate_limits: None,
            prompt_cache: None,
            hook_version: None,
            status: Status::Idle,
            no_news: None,
            interrupted: false,
            attention: None,
            questions: Vec::new(),
            running_tools: Vec::new(),
            last_tool: None,
            subagents: Vec::new(),
            background: None,
            session_crons: Vec::new(),
            total_cost_usd: None,
            cost_at_prompt: None,
            context_percent: None,
            context_tokens: None,
            context_window_size: None,
            last_prompt: None,
            last_result: None,
            last_error: None,
            error_details: None,
            compacting: false,
            started_at: now,
            updated_at: now,
            status_since: now,
            model_from_hook: false,
            turn_effort: None,
            in_turn: false,
            queued: false,
            halted: false,
            gave_up: false,
            waits: Vec::new(),
            question_events: 0,
            workflow_agents: BTreeMap::new(),
            workflow_over: false,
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
            self.start_over(msg, now);
        }

        self.updated_at = now;
        self.no_news = None;
        self.gave_up = false;
        if msg.event != HookEvent::StatusLine {
            self.hook_version = Some(msg.hook_version);
        }
        set_if_some(&mut self.session_id, &msg.session_id);
        set_if_some(&mut self.transcript_path, &msg.transcript_path);
        set_if_some(&mut self.wsl_distro, &msg.wsl_distro);
        // A subagent may work in a directory, and a permission mode, of its own.
        if msg.agent_id.is_none() || self.cwd.is_none() {
            set_if_some(&mut self.cwd, &msg.cwd);
        }
        if msg.agent_id.is_none() {
            set_if_some(&mut self.permission_mode, &msg.permission_mode);
            self.skip_permissions |= self.permission_mode.as_deref() == Some("bypassPermissions");
        }
        if let Some(sl) = &msg.statusline {
            self.apply_statusline(sl, now);
        }
        if let Some(usage) = &msg.usage {
            self.apply_usage(usage);
        }

        match (&msg.event, msg.agent_id.as_deref()) {
            (HookEvent::Notification { notification_type, message, .. }, agent) => {
                self.notification(notification_type.as_deref(), message.as_deref(), agent, now);
            }
            (_, Some(id)) => self.apply_to_agent(msg, id, now),
            (_, None) => self.apply_to_main(msg, now),
        }

        self.drop_waits(|s, w| matches!(&w.asker, Asker::Agent(id) if s.agent_over(id)));
        self.prune_subagents();
        self.settle(now);
    }

    /// Another session in the same pane.
    fn start_over(&mut self, msg: &HookMessage, now: SystemTime) {
        let mut fresh = Self::new(now);
        fresh.model_id = self.model_id.take();
        fresh.model = self.model.take();
        fresh.effort_level = self.effort_level.take();
        fresh.fast_mode = self.fast_mode;
        fresh.rate_limits = self.rate_limits;
        fresh.wsl_distro = self.wsl_distro.take();
        fresh.cwd = self.cwd.take();
        fresh.context_window_size = self.context_window_size;
        // `/clear` keeps the process and its flags. Any other start may be a new
        // `claude` without them (SessionEnd is often not delivered), and says
        // which mode it is in soon enough.
        let restarted = matches!(&msg.event, HookEvent::SessionStart { source: Some(s), .. } if s != "clear" && s != "compact");
        if self.status != Status::Ended && !restarted {
            fresh.skip_permissions = self.skip_permissions;
            fresh.permission_mode = self.permission_mode.take();
            // In case Claude Code counts on; if it starts at 0, `apply_statusline` notices.
            fresh.cost_at_prompt = self.total_cost_usd;
        }
        fresh.question_events = self.question_events;
        // The activity strip runs on across `/clear`: it's the same tab working.
        fresh.timeline = std::mem::take(&mut self.timeline);
        *self = fresh;
    }

    /// The session is over: Claude Code said so, or is seen to be gone.
    pub fn end(&mut self, now: SystemTime) {
        self.end_turn();
        self.background = None;
        self.waits.clear();
        self.attention = None;
        self.questions.clear();
        self.no_news = None;
        self.finish_everything(now);
        self.set_status(Status::Ended, now);
    }

    /// An event of the main conversation.
    fn apply_to_main(&mut self, msg: &HookMessage, now: SystemTime) {
        let tool_event = matches!(
            msg.event,
            HookEvent::PreToolUse(_) | HookEvent::PostToolUse { .. } | HookEvent::PostToolUseFailure { .. } | HookEvent::Stop { .. }
        );
        if tool_event && msg.statusline.as_ref().is_none_or(|sl| sl.saved_at.is_none()) {
            self.turn_effort = msg.effort.clone();
        }

        if let HookEvent::PreToolUse(call) | HookEvent::PermissionRequest(call) | HookEvent::PostToolUse { call, .. } | HookEvent::PostToolUseFailure { call, .. } = &msg.event
            && call.tool_name == ASK_TOOL
        {
            self.question_events += 1;
        }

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
                self.compacting = false;
                if source.as_deref() == Some("startup") {
                    self.cost_at_prompt = Some(0.0);
                }
                if source.as_deref() != Some("compact") {
                    // A process that just started has nothing running yet.
                    self.end_turn();
                    self.background = None;
                    self.finish_everything(now);
                }
            }
            HookEvent::SessionEnd { .. } => self.end(now),
            HookEvent::UserPromptSubmit { prompt } => {
                let report = prompt.trim_start().strip_prefix(REPORT_TAG);
                // Reports only come when their turn starts.
                let queued = self.in_turn && report.is_none();
                // The turn goes on, and so do its tools and what it asks: a message begun
                // before a dialog opened is sent with the dialog still open. An answer, the
                // next tool or the end of the turn closes that.
                let goes_on = queued && self.hears_interrupts();
                match report {
                    // Background work reporting back, not something you asked.
                    Some(report) => self.task_reported(report, now),
                    None => {
                        self.last_prompt = Some(one_line(prompt, PROMPT_CHARS)).filter(|p| !p.is_empty());
                        self.last_result = None;
                        self.cost_at_prompt = self.total_cost_usd.or(self.cost_at_prompt);
                        if !goes_on {
                            self.drop_waits(|_, w| w.asker == Asker::Unknown);
                        }
                    }
                }
                self.set_error(None, None);
                if !goes_on {
                    self.end_turn();
                }
                self.resume_turn();
                self.queued = queued;
            }
            HookEvent::PreToolUse(call) => {
                self.resume_turn();
                for over in self.drop_waits(|_, w| !matches!(w.asker, Asker::Agent(_)) && !w.outlasts_tools()) {
                    self.running_tools.retain(|t| t.tool_use_id.is_none() || t.tool_use_id != over.tool_use_id);
                }
                self.pre_tool_use(call, now);
                if question_label(Some(&call.tool_name)).is_some() {
                    self.wait_for(None, call, call.tool_use_id.clone());
                }
            }
            HookEvent::PermissionRequest(call) => {
                self.resume_turn();
                self.wait_for(None, call, None);
            }
            HookEvent::PostToolUse { call, response } => {
                self.resume_turn();
                self.answered(None, call);
                self.post_tool_use(call, response.as_ref(), now);
                self.queued &= !self.running_tools.is_empty();
            }
            HookEvent::PostToolUseFailure {
                call,
                error,
                is_interrupt,
            } => {
                self.answered(None, call);
                self.post_tool_use(call, None, now);
                // An interrupted tool doesn't mean that Claude goes on.
                if !is_interrupt {
                    self.resume_turn();
                    self.queued &= !self.running_tools.is_empty();
                    self.set_error(error.as_deref().map(|e| one_line(e, 80)), None);
                }
            }
            HookEvent::Stop {
                background_tasks,
                session_crons,
                last_message,
            } => {
                let goes_on = self.queued && self.hears_interrupts();
                self.end_turn();
                // A tool that failed on the way didn't keep Claude from answering.
                self.set_error(None, None);
                self.last_result = last_message.as_deref().map(|m| one_line(m, RESULT_CHARS)).filter(|m| !m.is_empty());
                if let Some(crons) = session_crons {
                    self.session_crons = crons.clone();
                }
                match background_tasks {
                    Some(tasks) => self.set_background(tasks.clone()),
                    None => self.guess_background(),
                }
                self.finish_foreground(background_tasks.as_deref(), now);
                if goes_on {
                    // That was the answer to the message before.
                    self.last_result = None;
                    self.resume_turn();
                }
            }
            HookEvent::StopFailure { error, details, message } => {
                self.end_turn();
                self.halted = true;
                let details = details.as_ref().or(message.as_ref()).map(|d| one_line(d, RESULT_CHARS));
                self.set_error(Some(error.clone().unwrap_or_else(|| "API error".into())), details);
                self.finish_foreground(None, now);
            }
            HookEvent::Interrupt { .. } => {
                let goes_on = self.queued;
                self.end_turn();
                self.waits.clear();
                self.finish_foreground(None, now);
                if goes_on {
                    self.resume_turn();
                } else {
                    self.halted = true;
                    self.interrupted = true;
                }
            }
            HookEvent::PreCompact { trigger } => {
                self.compacting = true;
                // `/compact` is a turn like any other. An automatic one may also
                // run while the session is idle, which it then still is.
                if trigger.as_deref() == Some("manual") {
                    self.resume_turn();
                    self.compacting = true;
                }
            }
            HookEvent::PostCompact { trigger } => {
                self.compacting = false;
                if trigger.as_deref() == Some("manual") {
                    self.in_turn = false;
                    self.queued = false;
                }
            }
            HookEvent::PostModelSwitch { to_model, .. } => {
                if let Some(model) = to_model {
                    self.set_model_from_hook(model);
                }
            }
            HookEvent::CwdChanged { new_cwd } => set_if_some(&mut self.cwd, new_cwd),
            HookEvent::SubagentStop { .. }
            | HookEvent::SubagentStart
            | HookEvent::Notification { .. }
            | HookEvent::StatusLine
            | HookEvent::Other { .. } => {}
        }
    }

    /// An event from inside a subagent: about that subagent only.
    fn apply_to_agent(&mut self, msg: &HookMessage, id: &str, now: SystemTime) {
        let workflow = msg.agent_type.as_deref() == Some(WORKFLOW_AGENT) || self.workflow_agents.contains_key(id);
        match &msg.event {
            HookEvent::SubagentStart if workflow => self.workflow_agent_runs(id),
            HookEvent::SubagentStart => self.subagent_start(id, msg.agent_type.as_deref(), now),
            HookEvent::SubagentStop { background_tasks } => {
                // Unknown ids are Claude Code's internal agents (prompt
                // suggestions, /btw). Their list of the session's work is as
                // good as any.
                if workflow {
                    self.workflow_agents.insert(id.to_owned(), false);
                } else if let Some(i) = self.agent_index(id) {
                    self.subagents[i].finish(now);
                }
                self.agent_went_on(id);
                self.waits.retain(|w| w.asker != Asker::new(Some(id)));
                if let Some(tasks) = background_tasks {
                    self.set_background(tasks.clone());
                }
                // The list may still have agents that are just done.
                let done: Vec<&str> = self.subagents.iter().filter(|a| a.finished).filter_map(|a| a.agent_id.as_deref()).chain([id]).collect();
                if let Some(tasks) = &mut self.background {
                    tasks.retain(|t| !(is_kind(t, "subagent") && t.id.as_deref().is_some_and(|t| done.contains(&t))));
                }
            }
            HookEvent::PreToolUse(call) => {
                let activity = describe_tool(call, self.cwd.as_deref());
                self.agent_works(msg, id, Some(activity), now);
                // What it asked before is settled: it wouldn't go on otherwise.
                self.waits.retain(|w| w.asker != Asker::new(Some(id)) || w.outlasts_tools());
                self.agent_went_on(id);
                if call.is_agent() {
                    self.agent_called(call, Some(id), now);
                }
                if question_label(Some(&call.tool_name)).is_some() {
                    self.wait_for(Some(id), call, call.tool_use_id.clone());
                }
            }
            HookEvent::PermissionRequest(call) => {
                self.agent_works(msg, id, Some(describe_tool(call, self.cwd.as_deref())), now);
                self.wait_for(Some(id), call, None);
            }
            HookEvent::PostToolUse { call, response } => {
                self.agent_works(msg, id, None, now);
                self.answered(Some(id), call);
                self.agent_went_on(id);
                self.agent_call_done(call, response.as_ref(), now);
            }
            HookEvent::PostToolUseFailure { call, .. } => {
                self.agent_works(msg, id, None, now);
                self.answered(Some(id), call);
                self.agent_went_on(id);
                self.agent_call_done(call, None, now);
            }
            HookEvent::PreCompact { .. } => self.agent_works(msg, id, Some("compacting".into()), now),
            HookEvent::PostCompact { .. } | HookEvent::SessionStart { .. } => self.agent_works(msg, id, None, now),
            _ => {}
        }
    }

    fn notification(&mut self, kind: Option<&str>, message: Option<&str>, agent: Option<&str>, now: SystemTime) {
        let asker = agent.map_or(Asker::Unknown, |id| Asker::new(Some(id)));
        let wait = |label: String| Wait { asker: asker.clone(), tool: None, tool_use_id: None, label };
        match kind {
            // Usually the event for the prompt itself came first and says more.
            Some("permission_prompt") if self.waits.is_empty() => {
                self.waits.push(wait(message.map_or_else(|| "Permission needed".into(), |m| one_line(m, 60))));
            }
            Some("elicitation_dialog" | "elicitation_url_dialog" | "agent_needs_input") => {
                self.waits.push(wait(message.map_or_else(|| "Input needed".into(), |m| one_line(m, 60))));
            }
            Some("elicitation_response" | "elicitation_complete") => {
                self.waits.retain(|w| w.tool.is_some() || w.asker != asker);
            }
            Some("idle_prompt") => {
                // Only sent when no agent runs in the background. (You may have
                // taken back the message that was queued.)
                self.in_turn = false;
                self.queued = false;
                self.compacting = false;
                self.waits.clear();
                self.running_tools.clear();
                if let Some(tasks) = &mut self.background {
                    tasks.retain(|t| !wakes_claude(t));
                }
                self.finish_everything(now);
            }
            // A usage limit stopped the turn, and Claude Code waited for its reset.
            Some("quota_auto_resume_fired") => {
                self.end_turn();
                self.resume_turn();
                self.set_error(None, None);
            }
            Some("quota_auto_resume_stale") => {
                self.waits = vec![Wait { asker: Asker::Main, ..wait("Limit reset: press Enter".into()) }];
            }
            Some("quota_auto_resume_disabled") => {
                self.end_turn();
                self.halted = true;
                let error = self.last_error.take().unwrap_or_else(|| "usage limit".into());
                let details = message.map_or_else(|| "Claude won't continue by itself".into(), |m| one_line(m, RESULT_CHARS));
                self.set_error(Some(error), Some(details));
            }
            _ => {}
        }
    }

    /// The status that follows from what is known now.
    fn settle(&mut self, now: SystemTime) {
        self.attention = self.waits.first().map(|w| w.label.clone());
        if !self.waits.iter().any(|w| w.tool.as_deref() == Some("AskUserQuestion")) {
            self.questions.clear();
        }
        if self.status == Status::Ended {
            return;
        }
        let (agents, workflows) = self.waiting_on();
        let status = if !self.waits.is_empty() {
            Status::WaitingForInput
        } else if self.in_turn || self.compacting {
            Status::Working
        } else if agents + workflows > 0 && !self.halted && !self.gave_up {
            Status::Background
        } else {
            Status::Idle
        };
        self.set_status(status, now);
    }

    /// A turn of the main conversation is under way. When the turn ends, use
    /// this and not the status to tell: the status also covers compaction and
    /// open questions.
    pub fn in_turn(&self) -> bool {
        self.in_turn
    }

    /// The subagents and workflows that keep the session from being finished,
    /// as far as Claude Code has said.
    pub fn waiting_on(&self) -> (usize, usize) {
        let count = |kind| self.background.iter().flatten().filter(|t| is_kind(t, kind) && in_flight(t)).count();
        (count("subagent"), count("workflow"))
    }

    /// Workflows in flight and how far their agents are.
    pub fn workflow(&self) -> Option<WorkflowProgress> {
        let running = self.workflow_agents.values().filter(|r| **r).count();
        let tasks: Vec<_> = self.background.iter().flatten().filter(|t| is_kind(t, "workflow") && in_flight(t)).collect();
        if self.workflow_over || (running == 0 && tasks.is_empty()) {
            return None;
        }
        let names = tasks.iter().filter_map(|t| t.name.clone().or_else(|| t.description.clone())).collect();
        Some(WorkflowProgress { names, running, done: self.workflow_agents.len() - running })
    }

    /// The session's effort level: the status line's, else the one its last
    /// turn ran at (which a skill can change for a while).
    pub fn effort(&self) -> Option<&str> {
        self.effort_level.as_deref().or(self.turn_effort.as_deref())
    }

    /// The model, its effort level and fast mode: `Opus 5.6 · medium · fast`.
    pub fn model_and_effort(&self) -> Option<String> {
        let mut out = self.model_name()?;
        if let Some(effort) = self.effort() {
            out.push_str(" · ");
            out.push_str(effort);
        }
        if self.fast_mode {
            out.push_str(" · fast");
        }
        Some(out)
    }

    /// The model and effort of a subagent where they aren't the session's, such
    /// as `Haiku 5.5 · low`.
    pub fn agent_difference(&self, agent: &Subagent) -> Option<String> {
        let model = agent.model.as_deref().filter(|m| match &self.model_id {
            Some(own) => !same_model(own, m),
            None => self.model_name() != Some(display_model(m)),
        });
        let effort = agent.effort.as_deref().filter(|e| self.effort() != Some(e));
        let parts: Vec<String> = model.map(display_model).into_iter().chain(effort.map(str::to_owned)).collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// The last error with what is known about it.
    pub fn error_text(&self) -> Option<String> {
        let error = self.last_error.as_ref()?;
        Some(match &self.error_details {
            Some(details) => format!("{error}: {details}"),
            None => error.clone(),
        })
    }

    /// The conversation is no longer in the prompt cache, so the next message
    /// writes all of it again.
    pub fn cache_cold(&self, now: SystemTime) -> bool {
        let expires = self.prompt_cache.and_then(|c| c.expires_at).filter(|t| *t > 0.0);
        expires.is_some_and(|t| now.duration_since(UNIX_EPOCH).is_ok_and(|n| n.as_secs_f64() >= t))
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
    /// subagent, `compacting`, `thinking`, or why or what it waits for.
    pub fn activity(&self) -> String {
        if let Some(quiet) = self.no_news {
            let minutes = quiet.as_secs() / 60;
            return if minutes < 60 { format!("no news for {minutes}m") } else { format!("no news for {}h{:02}m", minutes / 60, minutes % 60) };
        }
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
            Status::Background => {
                let (agents, workflows) = self.waiting_on();
                format!("waiting on {}", counted(&[(agents, "agent"), (workflows, "workflow")]))
            }
            Status::Idle => {
                if let Some(error) = &self.last_error {
                    return format!("error: {error}");
                }
                let idle = if self.interrupted { "interrupted" } else { Status::Idle.label() };
                // These may run for ever (a dev server, a log): worth knowing, no more.
                let count = |kind| self.background.iter().flatten().filter(|t| is_kind(t, kind) && in_flight(t)).count();
                match counted(&[(count("shell"), "shell"), (count("monitor"), "monitor")]) {
                    none if none.is_empty() => idle.into(),
                    running => format!("{idle} · {running} running"),
                }
            }
            Status::Ended => Status::Ended.label().into(),
        }
    }

    /// A one-line summary for the status bar, such as
    /// `✳ Opus · Edit app.rs · 2 agents · $0.42 · 37% ctx`.
    pub fn summary(&self) -> String {
        let model = self.model_name().unwrap_or_else(|| "Claude".into());
        let glyph = if self.no_news.is_some() { Status::Idle.glyph() } else { self.status.glyph() };
        let mut parts = vec![format!("{glyph} {model}"), self.activity()];
        let agents = self.running_subagents().count() + self.workflow().map_or(0, |w| w.running);
        if agents > 0 && self.status != Status::Background {
            parts.push(counted(&[(agents, "agent")]));
        }
        if let Some(cost) = self.total_cost_usd {
            parts.push(format!("${cost:.2}"));
        }
        if let Some(pct) = self.context_percent {
            parts.push(format!("{}% ctx", pct.round() as i64));
        }
        parts.join(" · ")
    }

    /// What the session has cost since your last prompt, with the background work
    /// that reported back since. `None` if it isn't known, as for a session
    /// nterm first saw in the middle of a turn.
    pub fn cost_since_prompt(&self) -> Option<f64> {
        Some((self.total_cost_usd? - self.cost_at_prompt?).max(0.0))
    }

    /// Claude is busy or needs the user: the tab should show it.
    pub fn is_active(&self) -> bool {
        matches!(self.status, Status::Working | Status::WaitingForInput)
    }

    /// How long since the last event.
    pub fn quiet_for(&self, now: SystemTime) -> Duration {
        now.duration_since(self.updated_at).unwrap_or_default()
    }

    /// The session claims to be working, or to wait for background work, but
    /// nothing has happened for longer than `after` ([`DEFAULT_STALE_AFTER`] is a
    /// reasonable choice). It may be running one long command, or have been
    /// killed. Waiting for input is never stale: the user may simply be away.
    pub fn is_stale(&self, now: SystemTime, after: Duration) -> bool {
        matches!(self.status, Status::Working | Status::Background) && self.quiet_for(now) > after
    }

    /// Notes when the session is stale: [`ClaudeSession::activity`] then says how
    /// long there has been no news, and the activity strip goes low. The next
    /// event undoes it.
    pub fn mark_quiet(&mut self, now: SystemTime, after: Duration) {
        if self.no_news.is_none() && !self.is_stale(now, after) {
            return;
        }
        self.no_news = Some(self.quiet_for(now));
        // Not `now`: the computer may have slept for hours in between.
        let since = self.updated_at + after;
        if self.status == Status::Background {
            // Work that never reports mustn't hold the session up for ever.
            self.gave_up = true;
            self.set_status(Status::Idle, since);
        } else {
            self.record(Status::Idle, since);
        }
    }

    fn set_status(&mut self, status: Status, now: SystemTime) {
        if self.status != status {
            self.status = status;
            self.status_since = now;
        }
        self.record(status, now);
    }

    /// Adds a change to the timeline.
    fn record(&mut self, status: Status, now: SystemTime) {
        if self.timeline.back().is_some_and(|(_, last)| *last == status) {
            return;
        }
        self.timeline.push_back((now, status));
        // Keep one change from before the window: it says how the window starts.
        let cutoff = now.checked_sub(TIMELINE_KEPT).unwrap_or(SystemTime::UNIX_EPOCH);
        while self.timeline.len() > 1 && self.timeline[1].0 <= cutoff {
            self.timeline.pop_front();
        }
    }

    /// The last `span` in `n` equal slots, oldest first: the status that took up
    /// most of each slot, or `None` for time before nterm saw the session.
    /// Needing you outweighs working, working outweighs waiting for background
    /// work, and that outweighs idle, at equal time.
    pub fn activity_slots(&self, now: SystemTime, span: Duration, n: usize) -> Vec<Option<Status>> {
        let start = now.checked_sub(span).unwrap_or(SystemTime::UNIX_EPOCH);
        let slot = span / n.max(1) as u32;
        (0..n)
            .map(|i| {
                let (a, b) = (start + slot * i as u32, start + slot * (i as u32 + 1));
                let mut time = [Duration::ZERO; STATUS_BY_RANK.len()];
                for (j, &(at, status)) in self.timeline.iter().enumerate() {
                    let until = self.timeline.get(j + 1).map_or(now, |(t, _)| *t);
                    let (from, to) = (at.max(a), until.min(b));
                    if let Ok(d) = to.duration_since(from) {
                        time[rank(status)] += d;
                    }
                }
                let best = (0..time.len()).max_by_key(|&r| time[r])?;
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

    /// The turn goes on, or a new one starts.
    fn resume_turn(&mut self) {
        self.in_turn = true;
        self.halted = false;
        self.interrupted = false;
        self.compacting = false;
    }

    /// Whether the main conversation has asked a question that is still open, as far as
    /// events tell. The number changes with each event about its questions, so whoever
    /// wants to know more about the dialog on screen knows when to look again.
    pub fn open_question(&self) -> Option<u64> {
        let asks = |w: &Wait| w.asker == Asker::Main && w.tool.as_deref() == Some(ASK_TOOL);
        self.waits.iter().any(asks).then_some(self.question_events)
    }

    /// The turn is over, however it ended. What it left in the background is
    /// for the caller, and agents there may still need the user.
    fn end_turn(&mut self) {
        self.in_turn = false;
        self.queued = false;
        self.halted = false;
        self.interrupted = false;
        self.compacting = false;
        self.running_tools.clear();
        self.drop_waits(|s, w| match &w.asker {
            Asker::Main => true,
            Asker::Agent(id) => !s.knows_agent(id),
            Asker::Unknown => !s.agents_run(),
        });
    }

    /// Whether the hooks report interrupts. Without that a turn may have ended
    /// unnoticed, and a message that seems to be queued starts a new one.
    fn hears_interrupts(&self) -> bool {
        self.hook_version >= Some(2)
    }

    /// Forgets the waits that are `over`, and returns them.
    fn drop_waits(&mut self, over: impl Fn(&Self, &Wait) -> bool) -> Vec<Wait> {
        let waits = std::mem::take(&mut self.waits);
        let (over, open) = waits.into_iter().partition(|w| over(self, w));
        self.waits = open;
        over
    }

    fn knows_agent(&self, id: &str) -> bool {
        self.agent_index(id).is_some() || self.workflow_agents.contains_key(id)
    }

    /// The agent `id` ran and is done.
    fn agent_over(&self, id: &str) -> bool {
        match self.agent_index(id) {
            Some(i) => self.subagents[i].finished,
            None => self.workflow_agents.get(id) == Some(&false),
        }
    }

    fn agents_run(&self) -> bool {
        self.running_subagents().next().is_some() || self.workflow_agents.values().any(|r| *r) || self.waiting_on() != (0, 0)
    }

    /// The agent `id` did something. Between turns only an agent can have asked,
    /// so take what nobody is known to have asked for as settled.
    fn agent_went_on(&mut self, id: &str) {
        if !self.in_turn && self.knows_agent(id) {
            self.waits.retain(|w| w.asker != Asker::Unknown);
        }
    }

    fn set_error(&mut self, error: Option<String>, details: Option<String>) {
        self.last_error = error;
        self.error_details = details;
    }

    /// `agent` (or the main conversation) needs the user before `call` can go on.
    /// A question announces itself twice, first with its id and then as a
    /// permission request without one: the first is kept.
    fn wait_for(&mut self, agent: Option<&str>, call: &ToolCall, id: Option<String>) {
        if self.questions.is_empty() {
            self.questions = call.questions();
        }
        let tool = Some(call.tool_name.clone());
        // A permission request has no id: find the running call it's about.
        let id = id.or_else(|| {
            let description = describe_tool(call, self.cwd.as_deref());
            let mut same = self.running_tools.iter().rev().filter(|t| agent.is_none() && t.name == call.tool_name);
            same.find(|t| t.description == description)?.tool_use_id.clone()
        });
        let asker = Asker::new(agent);
        let same_asker = |w: &Wait| w.asker == asker && w.tool == tool;
        if self.waits.iter().any(|w| same_asker(w) && (id.is_none() || w.tool_use_id.is_none() || w.tool_use_id == id)) {
            return;
        }
        let label = match question_label(tool.as_deref()) {
            Some(label) => {
                // Only one question is open at a time: the last one's answer
                // went missing.
                self.waits.retain(|w| !same_asker(w));
                self.questions = call.questions();
                label.to_owned()
            }
            None => format!("Permission: {}", short_tool_name(&call.tool_name)),
        };
        self.waits.push(Wait { asker, tool, tool_use_id: id, label });
    }

    /// `call` finished: what it asked is answered.
    fn answered(&mut self, agent: Option<&str>, call: &ToolCall) {
        let asker = Asker::new(agent);
        self.waits.retain(|w| {
            let settled = match (&w.tool_use_id, &call.tool_use_id) {
                (Some(asked), Some(done)) => asked == done,
                _ => w.tool.as_ref().is_none_or(|t| *t == call.tool_name),
            };
            // What an unknown asker wants names no tool: any result settles it for
            // the main conversation, see `agent_went_on` for the others.
            let asked = w.asker == asker || (agent.is_none() && w.asker == Asker::Unknown);
            !(asked && settled)
        });
    }

    /// A new list of the work in flight.
    fn set_background(&mut self, tasks: Vec<BackgroundTask>) {
        // A full list may have been cut, so what it lacks may still run.
        if tasks.len() < MAX_TASKS && !tasks.iter().any(|t| is_kind(t, "workflow") && in_flight(t)) {
            self.workflows_over();
        }
        self.background = Some(tasks);
    }

    /// The turn ended without a word on what still runs: add what nterm has seen
    /// start to what it last heard of.
    fn guess_background(&mut self) {
        let tasks = self.background.get_or_insert_default();
        for agent in self.subagents.iter().filter(|a| !a.finished && a.background && a.parent.is_none()) {
            if !tasks.iter().any(|t| t.id == agent.agent_id) {
                tasks.push(BackgroundTask {
                    id: agent.agent_id.clone(),
                    kind: Some("subagent".into()),
                    description: agent.description.clone(),
                    agent_type: agent.subagent_type.clone(),
                    ..BackgroundTask::default()
                });
            }
        }
        if self.workflow_agents.values().any(|r| *r) && !tasks.iter().any(|t| is_kind(t, "workflow")) {
            tasks.push(BackgroundTask { kind: Some("workflow".into()), ..BackgroundTask::default() });
        }
    }

    /// A background task reported back: `report` is what follows [`REPORT_TAG`].
    /// Monitors report many times, but agents and workflows once, when they end.
    fn task_reported(&mut self, report: &str, now: SystemTime) {
        let id = report.split_once("<task-id>").and_then(|(_, r)| r.split_once("</task-id>")).map(|(id, _)| id.trim());
        let (Some(id), Some(tasks)) = (id, &mut self.background) else { return };
        let before = tasks.len();
        tasks.retain(|t| !(wakes_claude(t) && t.id.as_deref() == Some(id)));
        if tasks.len() == before {
            return;
        }
        if !tasks.iter().any(|t| is_kind(t, "workflow")) {
            self.workflows_over();
        }
        if let Some(i) = self.agent_index(id) {
            self.subagents[i].finish(now);
        }
    }

    fn workflows_over(&mut self) {
        self.workflow_over = true;
        self.workflow_agents.values_mut().for_each(|running| *running = false);
    }

    /// A workflow's agent started or did something.
    fn workflow_agent_runs(&mut self, id: &str) {
        if self.workflow_over && !self.workflow_agents.contains_key(id) {
            self.workflow_agents.clear();
        }
        self.workflow_over = false;
        self.workflow_agents.insert(id.to_owned(), true);
    }

    fn agent_index(&self, id: &str) -> Option<usize> {
        self.subagents.iter().position(|a| a.agent_id.as_deref() == Some(id))
    }

    /// An event from inside the agent `id`: it runs, and does `activity`.
    fn agent_works(&mut self, msg: &HookMessage, id: &str, activity: Option<String>, now: SystemTime) {
        if msg.agent_type.as_deref() == Some(WORKFLOW_AGENT) || self.workflow_agents.contains_key(id) {
            self.workflow_agent_runs(id);
            return;
        }
        let i = match self.agent_index(id) {
            Some(i) => i,
            // One nterm didn't see start. Without a type it's one of Claude
            // Code's internal agents.
            None if msg.agent_type.is_some() => {
                self.subagents.push(Subagent {
                    agent_id: Some(id.to_owned()),
                    subagent_type: msg.agent_type.clone(),
                    ..Subagent::new(now)
                });
                self.subagents.len() - 1
            }
            None => return,
        };
        let agent = &mut self.subagents[i];
        agent.alive(now);
        agent.activity = activity;
        let model = match &msg.event {
            HookEvent::SessionStart { model, .. } => model,
            _ => &msg.model,
        };
        set_if_some(&mut agent.model, model);
        set_if_some(&mut agent.effort, &msg.effort);
    }

    /// An `Agent` tool call: the subagent it starts introduces itself next.
    fn agent_called(&mut self, call: &ToolCall, parent: Option<&str>, now: SystemTime) {
        self.subagents.push(Subagent {
            tool_use_id: call.tool_use_id.clone(),
            description: call.input_str("description").map(str::to_owned),
            subagent_type: call.input_str("subagent_type").map(str::to_owned),
            parent: parent.map(str::to_owned),
            background: call.tool_input.get("run_in_background").and_then(|v| v.as_bool()) == Some(true),
            ..Subagent::new(now)
        });
    }

    fn pre_tool_use(&mut self, call: &ToolCall, now: SystemTime) {
        if call.is_agent() {
            self.agent_called(call, None, now);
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
        self.agent_call_done(call, response, now);
    }

    /// An `Agent` tool call returned: the subagent is done, or runs on in the
    /// background.
    fn agent_call_done(&mut self, call: &ToolCall, response: Option<&ToolResponse>, now: SystemTime) {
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

    fn subagent_start(&mut self, id: &str, kind: Option<&str>, now: SystemTime) {
        // A resumed subagent.
        if let Some(i) = self.agent_index(id) {
            self.subagents[i].alive(now);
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
                agent.agent_id = Some(id.to_owned());
                agent.updated_at = now;
            }
            None => self.subagents.push(Subagent {
                agent_id: Some(id.to_owned()),
                subagent_type: kind.map(str::to_owned),
                ..Subagent::new(now)
            }),
        }
    }

    /// The turn ended: finish the subagents that ended with it. `tasks` is the
    /// work still in flight, if Claude Code said.
    fn finish_foreground(&mut self, tasks: Option<&[BackgroundTask]>, now: SystemTime) {
        // A workflow's own agents may be of any type and aren't listed, and a
        // full list may have been cut.
        if tasks.is_some_and(|t| t.len() >= MAX_TASKS || t.iter().any(|t| is_kind(t, "workflow") && in_flight(t))) {
            return;
        }
        let mut kept: Vec<String> = self.workflow_agents.iter().filter(|(_, running)| **running).map(|(id, _)| id.clone()).collect();
        for agent in self.subagents.iter_mut().filter(|a| !a.finished) {
            let listed = tasks.is_some_and(|t| t.iter().any(|t| is_kind(t, "subagent") && t.id.is_some() && t.id == agent.agent_id));
            agent.background |= listed;
            // A subagent runs on with the one that started it.
            let nested = agent.parent.as_ref().is_some_and(|p| kept.contains(p));
            if listed || nested || (tasks.is_none() && agent.background) {
                kept.extend(agent.agent_id.clone());
            } else {
                agent.finish(now);
            }
        }
        if !self.agents_run() {
            self.waits.retain(|w| w.asker != Asker::Unknown);
        }
    }

    /// No agent of any kind runs any more.
    fn finish_everything(&mut self, now: SystemTime) {
        self.workflows_over();
        for agent in &mut self.subagents {
            agent.finish(now);
        }
    }

    fn prune_subagents(&mut self) {
        while self.subagents.len() > MAX_SUBAGENTS {
            match self.subagents.iter().position(|a| a.finished) {
                Some(i) => self.subagents.remove(i),
                None => break,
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

    fn apply_statusline(&mut self, sl: &StatusLine, now: SystemTime) {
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
            // Counting started over.
            self.cost_at_prompt = self.cost_at_prompt.map(|before| if cost < before { 0.0 } else { before });
        }
        if let Some(cw) = &sl.context_window {
            set_if_some(&mut self.context_window_size, &cw.context_window_size);
            set_if_some(&mut self.context_tokens, &cw.total_input_tokens);
            set_if_some(&mut self.context_percent, &cw.used_percentage);
        }
        set_if_some(&mut self.title, &sl.session_name);

        let effort = sl.effort.as_ref().and_then(|e| e.level.clone());
        let saved_at = sl.saved_at.map(|s| UNIX_EPOCH + Duration::from_secs(s));
        if saved_at.is_some() {
            // Saved by a status line that knows effort: having none says that
            // the model has none.
            self.effort_level = effort;
            self.fast_mode = sl.fast_mode == Some(true);
            self.turn_effort = None;
        } else {
            set_if_some(&mut self.effort_level, &effort);
            set_if_some_to(&mut self.fast_mode, sl.fast_mode);
        }
        if let Some(limits) = sl.rate_limits {
            self.rate_limits = Some((limits, saved_at.map_or(now, |t| t.min(now))));
        }
        set_if_some(&mut self.prompt_cache, &sl.prompt_cache);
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

fn set_if_some_to<T>(slot: &mut T, value: Option<T>) {
    if let Some(v) = value {
        *slot = v;
    }
}

/// `2 agents, 1 workflow`, leaving out what there is none of.
fn counted(counts: &[(usize, &str)]) -> String {
    let parts: Vec<String> =
        counts.iter().filter(|(n, _)| *n > 0).map(|(n, what)| format!("{n} {what}{}", if *n == 1 { "" } else { "s" })).collect();
    parts.join(", ")
}

fn is_kind(task: &BackgroundTask, kind: &str) -> bool {
    task.kind.as_deref() == Some(kind)
}

/// Whether Claude carries on when the task ends. Shells and monitors may run for
/// ever, so a session doesn't count as waiting for them.
fn wakes_claude(task: &BackgroundTask) -> bool {
    is_kind(task, "subagent") || is_kind(task, "workflow")
}

/// Listed tasks are in flight, unless their status says otherwise.
fn in_flight(task: &BackgroundTask) -> bool {
    !matches!(task.status.as_deref(), Some("completed" | "failed" | "killed" | "stopped" | "cancelled"))
}

/// Whether two ids name the same model, whatever release date or context window
/// they carry: `claude-opus-5`, `claude-opus-5-20261001` and `claude-opus-5[1m]`,
/// but not `claude-opus-5-6`.
fn same_model(a: &str, b: &str) -> bool {
    fn bare(id: &str) -> &str {
        let id = id.split('[').next().unwrap_or(id);
        match id.rsplit_once(['-', '@']) {
            Some((rest, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => rest,
            _ => id,
        }
    }
    bare(a).eq_ignore_ascii_case(bare(b))
}

/// A display name for a model id: `claude-opus-5-5` gives `Opus 5.5`,
/// `claude-3-5-haiku-20241022` gives `Haiku 3.5`. The family is the first word
/// after `claude`, so new ones need no change here. Ids of other makers come
/// back unchanged.
pub fn display_model(id: &str) -> String {
    let base = id.split('[').next().unwrap_or(id).to_ascii_lowercase();
    let tokens: Vec<&str> = base.split(['-', '.', '_', '/', '@']).collect();
    let after = tokens.iter().position(|t| *t == "claude").map_or(tokens.len(), |i| i + 1);
    let Some(family) = tokens[after..].iter().find(|t| t.len() > 2 && t.bytes().all(|b| b.is_ascii_lowercase())) else {
        return id.to_owned();
    };
    let version: Vec<&str> = tokens
        .iter()
        .copied()
        .filter(|t| (1..=2).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    if version.is_empty() {
        return id.to_owned();
    }
    let mut name = family[..1].to_ascii_uppercase() + &family[1..];
    name.push(' ');
    name.push_str(&version.join("."));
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
    fn cost_since_your_last_prompt() {
        let mut s = ClaudeSession::new(at(0));
        let mut cents = |id: &str, event: &str, rest: &str, cost: Option<f64>| {
            let cost = cost.map(|c| format!(r#","statusline":{{"cost":{{"total_cost_usd":{c}}}}}"#)).unwrap_or_default();
            feed(&mut s, 1, &format!(r#"{{"session_id":"{id}","hook_event_name":"{event}"{rest}{cost}}}"#));
            s.cost_since_prompt().map(|c| (c * 100.0).round() as i64)
        };
        // All of a new session's cost is the first prompt's.
        assert_eq!(cents("a", "SessionStart", r#","source":"startup""#, None), None);
        assert_eq!(cents("a", "UserPromptSubmit", r#","prompt":"go""#, None), None);
        assert_eq!(cents("a", "Stop", "", Some(0.5)), Some(50));
        assert_eq!(cents("a", "UserPromptSubmit", r#","prompt":"more""#, Some(0.75)), Some(0));
        assert_eq!(cents("a", "Stop", "", Some(1.0)), Some(25));
        // Background work reporting back is still about that prompt.
        assert_eq!(cents("a", "UserPromptSubmit", r#","prompt":"<task-notification>done</task-notification>""#, Some(1.5)), Some(75));
        // After /clear the cost starts at 0 again, or, if it ever doesn't, goes on.
        assert_eq!(cents("b", "SessionStart", r#","source":"clear""#, None), None);
        assert_eq!(cents("b", "UserPromptSubmit", r#","prompt":"next""#, None), None);
        assert_eq!(cents("b", "Stop", "", Some(0.25)), Some(25));
        assert_eq!(cents("c", "SessionStart", r#","source":"clear""#, None), None);
        assert_eq!(cents("c", "Stop", "", Some(0.5)), Some(25));
        // First seen in the middle: unknown until you send something.
        assert_eq!(cents("d", "SessionStart", r#","source":"resume""#, Some(9.0)), None);
        assert_eq!(cents("d", "UserPromptSubmit", r#","prompt":"hi""#, Some(9.0)), Some(0));
        assert_eq!(cents("d", "Stop", "", Some(9.5)), Some(50));
    }

    #[test]
    fn a_failed_tool_is_forgotten_when_claude_answers() {
        let mut s = ClaudeSession::new(at(0));
        feed(&mut s, 0, r#"{"hook_event_name":"UserPromptSubmit","prompt":"x"}"#);
        feed(&mut s, 1, r#"{"hook_event_name":"PostToolUseFailure","tool_name":"Bash","error":"exit 1"}"#);
        assert_eq!(s.error_text().as_deref(), Some("exit 1"));
        feed(&mut s, 2, r#"{"hook_event_name":"Stop","last_assistant_message":"Fixed."}"#);
        assert_eq!((s.error_text(), s.activity().as_str()), (None, "idle"));
        // An error that ends the turn stays.
        feed(&mut s, 3, r#"{"hook_event_name":"StopFailure","error":"overloaded"}"#);
        assert_eq!(s.error_text().as_deref(), Some("overloaded"));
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
        assert_eq!(s.status, Status::Background);
        assert_eq!(s.summary(), "✳ Opus · waiting on 1 agent · $0.90 · 41% ctx");
        feed(
            &mut s,
            40,
            r#"{"session_id":"s1","hook_event_name":"SubagentStop","agent_id":"a-review","agent_type":"general-purpose"}"#,
        );
        assert_eq!(s.running_subagents().count(), 0);
        assert_eq!(s.status, Status::Idle);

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
        assert_eq!(display_model("claude-mythos-5-2"), "Mythos 5.2");
        assert_eq!(display_model("claude-fable-5-5[1m]"), "Fable 5.5");
        assert_eq!(display_model("us.anthropic.claude-opus-5-6-v1:0"), "Opus 5.6");
        // Families nobody has heard of yet.
        assert_eq!(display_model("claude-ballad-7"), "Ballad 7");
        assert_eq!(display_model("claude-next"), "claude-next");
    }

    #[test]
    fn same_model_ignores_dates_and_windows_only() {
        assert!(same_model("claude-opus-5", "claude-opus-5-20261001"));
        assert!(same_model("claude-opus-5[1m]", "claude-opus-5"));
        assert!(same_model("claude-opus-5@20261001", "claude-opus-5-20261001[1m]"));
        assert!(!same_model("claude-opus-5", "claude-opus-5-6"));
        assert!(!same_model("claude-opus-5-5", "claude-opus-5-6"));

        let mut s = started("claude-opus-5");
        ev(&mut s, 1, "PostModelSwitch", r#""to_model":"claude-opus-5-6""#);
        assert_eq!(s.model_name().as_deref(), Some("Opus 5.6"));
    }

    /// Feeds an event of the main conversation of session `s1`.
    fn ev(s: &mut ClaudeSession, secs: u64, name: &str, fields: &str) {
        let sep = if fields.is_empty() { "" } else { "," };
        feed(s, secs, &format!(r#"{{"session_id":"s1","hook_event_name":"{name}"{sep}{fields}}}"#));
    }

    /// The same from inside the subagent `id`.
    fn agent_ev(s: &mut ClaudeSession, secs: u64, id: &str, kind: &str, name: &str, fields: &str) {
        let sep = if fields.is_empty() { "" } else { "," };
        ev(s, secs, name, &format!(r#""agent_id":"{id}","agent_type":"{kind}"{sep}{fields}"#));
    }

    /// A session with a turn under way since second 0.
    fn started(model: &str) -> ClaudeSession {
        let mut s = ClaudeSession::new(at(0));
        ev(&mut s, 0, "SessionStart", &format!(r#""source":"startup","model":"{model}""#));
        ev(&mut s, 0, "UserPromptSubmit", r#""prompt":"go""#);
        s
    }

    const ASK: &str = r#""tool_name":"AskUserQuestion","tool_use_id":"q1","tool_input":{"questions":[{"question":"Which one?","options":[{"label":"A"}]}]}"#;
    const READ: &str = r#""tool_name":"Read","tool_use_id":"r1","tool_input":{"file_path":"/x"}"#;

    #[test]
    fn a_question_stays_open_until_its_own_answer() {
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 1, "PreToolUse", READ);
        ev(&mut s, 1, "PreToolUse", ASK);
        assert_eq!(s.status, Status::WaitingForInput);
        // Claude Code follows up with a permission request, which has no id.
        ev(&mut s, 1, "PermissionRequest", &ASK.replace(r#""tool_use_id":"q1","#, ""));
        ev(&mut s, 7, "Notification", r#""notification_type":"permission_prompt","message":"Claude needs your permission""#);
        assert_eq!(s.attention.as_deref(), Some("Question"));
        assert_eq!(s.questions[0].question.as_deref(), Some("Which one?"));
        assert_eq!(s.questions[0].options[0].label, "A");

        // Agents and other tools of the main conversation carry on meanwhile.
        for (i, name) in ["PreToolUse", "PostToolUse", "PostToolUseFailure"].iter().enumerate() {
            agent_ev(&mut s, 8 + i as u64, "a1", "Explore", name, READ);
            assert_eq!(s.status, Status::WaitingForInput, "{name}");
        }
        agent_ev(&mut s, 12, "a1", "Explore", "SubagentStop", r#""background_tasks":[]"#);
        ev(&mut s, 13, "PostToolUse", READ);
        ev(&mut s, 14, "PreToolUse", &READ.replace("r1", "r2"));
        assert_eq!((s.status, s.activity().as_str()), (Status::WaitingForInput, "Question"));

        ev(&mut s, 20, "PostToolUse", ASK);
        assert_eq!(s.status, Status::Working);
        assert_eq!(s.attention, None);
        assert!(s.questions.is_empty());
    }

    #[test]
    fn an_open_question_is_the_main_conversations() {
        let mut s = started("claude-opus-5-6");
        let request = ASK.replace(r#""tool_use_id":"q1","#, "");
        agent_ev(&mut s, 1, "a1", "Explore", "PreToolUse", ASK);
        assert_eq!(s.open_question(), None);
        ev(&mut s, 2, "PreToolUse", ASK);
        let asked = s.open_question().unwrap();
        // The dialog is there with the permission request.
        ev(&mut s, 2, "PermissionRequest", &request);
        let open = s.open_question().unwrap();
        assert_ne!(open, asked);
        // Other events say nothing about it.
        agent_ev(&mut s, 3, "a1", "Explore", "PostToolUse", READ);
        ev(&mut s, 3, "PostToolUse", READ);
        assert_eq!(s.open_question(), Some(open));
        ev(&mut s, 4, "PostToolUse", ASK);
        assert_eq!(s.open_question(), None);
        // The next one, also after /clear, is never taken for one of those.
        ev(&mut s, 5, "SessionStart", r#""source":"clear","session_id":"other""#);
        ev(&mut s, 6, "PreToolUse", &format!(r#"{ASK},"session_id":"other""#));
        assert!(s.open_question().unwrap() > open);
        // A permission isn't a question.
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 1, "PermissionRequest", r#""tool_name":"Bash","tool_input":{"command":"ls"}"#);
        assert_eq!((s.status, s.open_question()), (Status::WaitingForInput, None));
    }

    /// As recorded with Claude Code 2.1.354, where a draft stays in the prompt below a
    /// question.
    #[test]
    fn a_question_stays_when_you_send_a_draft() {
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 1, "PreToolUse", &format!("{ASK},{V2}"));
        let open = s.open_question();
        ev(&mut s, 3, "UserPromptSubmit", &format!(r#""prompt":"my note",{V2}"#));
        assert_eq!((s.status, s.questions.len(), s.open_question()), (Status::WaitingForInput, 1, open));
        ev(&mut s, 9, "PostToolUse", &format!("{ASK},{V2}"));
        assert_eq!((s.status, s.open_question()), (Status::Working, None));
    }

    #[test]
    fn what_else_closes_a_question() {
        for (name, fields, then) in [
            ("Interrupt", r#""source":"user","reason":"permission_denied""#, Status::Idle),
            ("UserPromptSubmit", r#""prompt":"never mind""#, Status::Working),
            ("Stop", r#""background_tasks":[]"#, Status::Idle),
            ("SessionEnd", "", Status::Ended),
        ] {
            let mut s = started("claude-opus-5-6");
            ev(&mut s, 1, "PreToolUse", ASK);
            ev(&mut s, 2, name, fields);
            assert_eq!((s.status, s.attention.as_deref(), s.questions.len()), (then, None, 0), "{name}");
        }
        // A plan is a question too.
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 1, "PreToolUse", r#""tool_name":"ExitPlanMode","tool_use_id":"p1","tool_input":{}"#);
        ev(&mut s, 1, "PermissionRequest", r#""tool_name":"ExitPlanMode","tool_input":{}"#);
        assert_eq!(s.activity(), "Plan approval");
        ev(&mut s, 5, "PostToolUse", r#""tool_name":"ExitPlanMode","tool_use_id":"p1""#);
        assert_eq!(s.status, Status::Working);
    }

    /// As recorded with Claude Code 2.1.354: a message you began before Claude asked
    /// is sent with Enter while the dialog stays open, which only then takes keys.
    #[test]
    fn a_message_sent_under_a_dialog_leaves_it_open() {
        let bash = r#""tool_name":"Bash","tool_use_id":"b1","tool_input":{"command":"touch x"}"#;
        let plan = r#""tool_name":"ExitPlanMode","tool_use_id":"p1","tool_input":{}"#;
        for (call, label, questions) in [(ASK, "Question", 1), (bash, "Permission: Bash", 0), (plan, "Plan approval", 0)] {
            let asked = || {
                let mut s = started("claude-opus-5-6");
                ev(&mut s, 1, "PreToolUse", &format!("{call},{V2}"));
                let without_id = call.split(',').filter(|f| !f.contains("tool_use_id")).collect::<Vec<_>>().join(",");
                ev(&mut s, 1, "PermissionRequest", &format!("{without_id},{V2}"));
                ev(&mut s, 4, "UserPromptSubmit", &format!(r#""prompt":"my note",{V2}"#));
                assert_eq!((s.status, s.attention.as_deref(), s.questions.len()), (Status::WaitingForInput, Some(label), questions));
                assert_eq!((s.last_prompt.as_deref(), s.status_since), (Some("my note"), at(1)), "it has waited all along");
                s
            };
            let open = |s: &ClaudeSession| s.attention.is_some() || !s.questions.is_empty();
            // You answer, and Claude gets the message along with that.
            let mut s = asked();
            ev(&mut s, 6, "PostToolUse", call);
            assert_eq!((s.status, open(&s)), (Status::Working, false));
            ev(&mut s, 7, "Stop", r#""background_tasks":[]"#);
            assert_eq!(s.status, Status::Idle);
            // You turn it down with Esc, and Claude goes on with the message.
            let mut s = asked();
            ev(&mut s, 6, "Interrupt", r#""source":"user""#);
            assert_eq!((s.status, open(&s)), (Status::Working, false));
            ev(&mut s, 7, "Stop", r#""background_tasks":[]"#);
            assert_eq!(s.status, Status::Idle);
            // Should its end go unheard, that of the turn is the latest.
            let mut s = asked();
            ev(&mut s, 7, "Stop", r#""background_tasks":[]"#);
            assert!(!open(&s));
        }
    }

    /// As recorded with Claude Code 2.1.354: nothing comes for a plan you sent
    /// back with a word on what to change.
    #[test]
    fn a_plan_sent_back_is_answered() {
        let plan = r#""tool_name":"ExitPlanMode","tool_use_id":"p1","tool_input":{}"#;
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 1, "PreToolUse", plan);
        ev(&mut s, 1, "PermissionRequest", r#""tool_name":"ExitPlanMode","tool_input":{}"#);
        ev(&mut s, 7, "Notification", r#""notification_type":"permission_prompt","message":"Claude needs your permission""#);
        assert_eq!((s.status, s.activity().as_str()), (Status::WaitingForInput, "Plan approval"));
        ev(&mut s, 20, "PreToolUse", READ);
        assert_eq!((s.status, s.activity().as_str()), (Status::Working, "Read x"));
        ev(&mut s, 21, "PostToolUse", READ);
        assert_eq!((s.status, s.activity().as_str()), (Status::Working, "thinking"), "the plan isn't a running tool either");
        // The next plan is a new question.
        ev(&mut s, 30, "PreToolUse", &plan.replace("p1", "p2"));
        assert_eq!(s.activity(), "Plan approval");
    }

    const V2: &str = r#""hook_version":2"#;

    /// What you type while Claude works is queued. Recorded with Claude Code
    /// 2.1.354: `UserPromptSubmit` comes when you send it, and nothing when Claude
    /// gets to it.
    #[test]
    fn a_queued_message_goes_on_after_an_interrupt() {
        let queue = |s: &mut ClaudeSession| ev(s, 3, "UserPromptSubmit", &format!(r#""prompt":"and that",{V2}"#));
        // While Claude writes, or runs a tool.
        for tool in [false, true] {
            let mut s = started("claude-opus-5-6");
            if tool {
                ev(&mut s, 1, "PreToolUse", READ);
            }
            queue(&mut s);
            assert_eq!(s.activity(), if tool { "Read x" } else { "thinking" }, "the tool runs on");
            ev(&mut s, 4, "Interrupt", r#""source":"user","reason":"stop""#);
            assert_eq!((s.status, s.activity().as_str(), s.in_turn(), s.interrupted), (Status::Working, "thinking", true, false));
            // That was the queue.
            ev(&mut s, 5, "Interrupt", r#""source":"user","reason":"stop""#);
            assert_eq!((s.status, s.activity().as_str()), (Status::Idle, "interrupted"));
        }

        // Claude gets it along with the results of all the running tools.
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 1, "PreToolUse", READ);
        ev(&mut s, 1, "PreToolUse", &READ.replace("r1", "r2"));
        queue(&mut s);
        ev(&mut s, 4, "PostToolUse", READ);
        let mut early = s.clone();
        ev(&mut early, 5, "Interrupt", "");
        assert_eq!(early.status, Status::Working);
        ev(&mut s, 5, "PostToolUse", &READ.replace("r1", "r2"));
        ev(&mut s, 6, "Interrupt", "");
        assert_eq!((s.status, s.activity().as_str()), (Status::Idle, "interrupted"));

        // A report isn't queued: its event comes when Claude gets to it.
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 3, "UserPromptSubmit", r#""prompt":"<task-notification><task-id>w1</task-id>""#);
        ev(&mut s, 4, "Interrupt", "");
        assert_eq!(s.status, Status::Idle);
    }

    #[test]
    fn a_queued_message_is_the_next_turn() {
        let queued = |fields: &str| {
            let mut s = started("claude-opus-5-6");
            ev(&mut s, 3, "UserPromptSubmit", &format!(r#""prompt":"and that"{fields}"#));
            ev(&mut s, 8, "Stop", &format!(r#""background_tasks":[],"last_assistant_message":"First."{fields}"#));
            s
        };
        let mut s = queued(&format!(",{V2}"));
        assert_eq!((s.status, s.in_turn(), s.last_result.as_deref()), (Status::Working, true, None));
        assert_eq!(s.last_prompt.as_deref(), Some("and that"));
        // You took it back before Claude got to it.
        let mut back = s.clone();
        ev(&mut back, 70, "Notification", r#""notification_type":"idle_prompt""#);
        assert_eq!(back.status, Status::Idle);
        ev(&mut s, 16, "Stop", r#""background_tasks":[],"last_assistant_message":"Second.""#);
        assert_eq!((s.status, s.last_result.as_deref()), (Status::Idle, Some("Second.")));

        // Hooks without Interrupt: you may have stopped the turn before.
        assert_eq!(queued("").status, Status::Idle);
    }

    /// Recorded with Claude Code 2.1.354, but for the agent `a2`.
    #[test]
    fn an_agents_prompt_outlives_the_main_turn() {
        let touch = r#""tool_name":"Bash","tool_use_id":"b1","tool_input":{"command":"touch x"}"#;
        let asked = || {
            let mut s = started("claude-opus-5-6");
            agent_ev(&mut s, 1, "a1", "Explore", "SubagentStart", "");
            agent_ev(&mut s, 1, "a1", "Explore", "PreToolUse", touch);
            agent_ev(&mut s, 1, "a1", "Explore", "PermissionRequest", r#""tool_name":"Bash","tool_input":{"command":"touch x"}"#);
            ev(&mut s, 4, "Stop", TASKS);
            ev(&mut s, 6, "Notification", r#""notification_type":"permission_prompt","message":"Claude needs your permission""#);
            assert_eq!((s.status, s.activity().as_str()), (Status::WaitingForInput, "Permission: Bash"));
            s
        };
        // Another agent's report starts a turn, and that ends.
        let mut s = asked();
        ev(&mut s, 7, "UserPromptSubmit", r#""prompt":"<task-notification>\n<task-id>a2</task-id>""#);
        ev(&mut s, 8, "Stop", TASKS);
        assert_eq!(s.activity(), "Permission: Bash");
        agent_ev(&mut s, 12, "a1", "Explore", "PostToolUse", touch);
        assert_eq!((s.status, s.activity().as_str()), (Status::Background, "waiting on 2 agents, 1 workflow"));

        // What else closes it: the agent is gone, or you stopped everything.
        for (name, fields, then) in [
            ("Stop", r#""background_tasks":[]"#, Status::Idle),
            ("UserPromptSubmit", r#""prompt":"<task-notification><task-id>a1</task-id>""#, Status::Working),
            ("Interrupt", "", Status::Idle),
            ("SessionStart", r#""source":"resume""#, Status::Idle),
            ("SessionEnd", "", Status::Ended),
            ("Notification", r#""notification_type":"idle_prompt""#, Status::Idle),
        ] {
            let mut s = asked();
            ev(&mut s, 20, name, fields);
            assert_eq!((s.status, s.attention.as_deref()), (then, None), "{name}");
        }
        let mut s = asked();
        agent_ev(&mut s, 20, "a1", "Explore", "SubagentStop", TASKS);
        assert_eq!((s.status, s.activity().as_str()), (Status::Background, "waiting on 1 agent, 1 workflow"));
    }

    #[test]
    fn a_form_is_over_when_its_agent_goes_on() {
        let form = r#""notification_type":"elicitation_dialog","message":"form""#;
        let mcp = r#""tool_name":"mcp__x__y","tool_use_id":"m1","tool_input":{}"#;
        let list = r#""background_tasks":[{"id":"a1","type":"subagent"}]"#;
        // Notifications don't say who asks.
        let asked = |form_first: bool| {
            let mut s = started("claude-opus-5-6");
            agent_ev(&mut s, 1, "a1", "Explore", "PreToolUse", mcp);
            let events = [("Stop", list), ("Notification", form)];
            for i in if form_first { [1, 0] } else { [0, 1] } {
                ev(&mut s, 2, events[i].0, events[i].1);
            }
            assert_eq!((s.status, s.activity().as_str()), (Status::WaitingForInput, "form"));
            s
        };
        for form_first in [false, true] {
            for (name, fields) in [("PostToolUse", mcp), ("PostToolUseFailure", mcp), ("PreToolUse", READ), ("SubagentStop", list)] {
                let mut s = asked(form_first);
                // Claude Code's internal agents say nothing about it.
                ev(&mut s, 3, "SubagentStop", r#""agent_id":"internal""#);
                assert_eq!(s.status, Status::WaitingForInput);
                agent_ev(&mut s, 3, "a1", "Explore", name, fields);
                assert_eq!(s.attention, None, "{name}");
                assert_eq!(s.status, if name == "SubagentStop" { Status::Idle } else { Status::Background }, "{name}");
            }
            for kind in ["elicitation_response", "elicitation_complete"] {
                let mut s = asked(form_first);
                ev(&mut s, 3, "Notification", &format!(r#""notification_type":"{kind}""#));
                assert_eq!(s.status, Status::Background, "{kind}");
            }
            let mut s = asked(form_first);
            ev(&mut s, 3, "Stop", r#""background_tasks":[]"#);
            assert_eq!(s.status, Status::Idle, "nobody is left who could ask");
        }

        // During a turn it may be the main conversation's.
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 1, "PreToolUse", mcp);
        ev(&mut s, 2, "Notification", form);
        agent_ev(&mut s, 3, "a1", "Explore", "PreToolUse", READ);
        assert_eq!(s.status, Status::WaitingForInput);
        ev(&mut s, 4, "PostToolUse", mcp);
        assert_eq!(s.status, Status::Working);
    }

    #[test]
    fn permission_prompts_belong_to_who_asked() {
        let bash = |id: &str, cmd: &str| format!(r#""tool_name":"Bash","tool_use_id":"{id}","tool_input":{{"command":"{cmd}"}}"#);
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 1, "PreToolUse", &bash("b1", "rm x"));
        ev(&mut s, 1, "PreToolUse", &bash("b2", "ls"));
        ev(&mut s, 1, "PermissionRequest", r#""tool_name":"Bash","tool_input":{"command":"rm x"}"#);
        // The other command finishing answers nothing.
        ev(&mut s, 2, "PostToolUse", &bash("b2", "ls"));
        assert_eq!((s.status, s.attention.as_deref()), (Status::WaitingForInput, Some("Permission: Bash")));
        ev(&mut s, 3, "PostToolUse", &bash("b1", "rm x"));
        assert_eq!(s.status, Status::Working);

        // Denied with a word on what to do instead: Claude goes on to that.
        ev(&mut s, 4, "PreToolUse", &bash("b3", "rm y"));
        ev(&mut s, 4, "PermissionRequest", r#""tool_name":"Bash","tool_input":{"command":"rm y"}"#);
        ev(&mut s, 9, "PreToolUse", READ);
        assert_eq!(s.status, Status::Working);

        // A subagent's prompt: only that subagent going on closes it.
        agent_ev(&mut s, 10, "a1", "Explore", "PermissionRequest", r#""tool_name":"Bash","tool_input":{}"#);
        agent_ev(&mut s, 11, "a2", "Explore", "PreToolUse", READ);
        ev(&mut s, 11, "PostToolUse", READ);
        assert_eq!(s.status, Status::WaitingForInput);
        agent_ev(&mut s, 12, "a1", "Explore", "PostToolUse", &bash("b4", "ls"));
        assert_eq!(s.status, Status::Working);
        // As does its end.
        agent_ev(&mut s, 13, "a1", "Explore", "PermissionRequest", r#""tool_name":"Bash","tool_input":{}"#);
        agent_ev(&mut s, 14, "a1", "Explore", "SubagentStop", "");
        assert_eq!(s.status, Status::Working);
    }

    const TASKS: &str = r#""background_tasks":[
        {"id":"w1","type":"workflow","status":"running","name":"docs-check"},
        {"id":"a1","type":"subagent","status":"running","agent_type":"Explore"},
        {"id":"a2","type":"subagent","status":"running","agent_type":"Explore"},
        {"id":"s1","type":"shell","status":"running"}]"#;

    #[test]
    fn a_turn_that_leaves_agents_running_is_not_over() {
        let mut s = started("claude-opus-5-6");
        agent_ev(&mut s, 1, "a1", "Explore", "SubagentStart", "");
        agent_ev(&mut s, 1, "a2", "Explore", "SubagentStart", "");
        ev(&mut s, 5, "Stop", TASKS);
        assert_eq!(s.status, Status::Background);
        assert_eq!(s.activity(), "waiting on 2 agents, 1 workflow");
        assert_eq!(s.running_subagents().count(), 2);

        // They work on without that being the main conversation's work.
        agent_ev(&mut s, 6, "a1", "Explore", "PreToolUse", READ);
        assert_eq!(s.status, Status::Background);
        assert!(s.running_tools.is_empty());
        assert_eq!(s.subagents[0].activity.as_deref(), Some("Read x"));

        // The stopping agent may still be in its own list, as may the one before.
        agent_ev(&mut s, 7, "a1", "Explore", "SubagentStop", TASKS);
        assert_eq!(s.activity(), "waiting on 1 agent, 1 workflow");
        agent_ev(&mut s, 8, "a2", "Explore", "SubagentStop", TASKS);
        assert_eq!(s.activity(), "waiting on 1 workflow");

        // The workflow reports, Claude sums up, and only a shell is left.
        ev(&mut s, 9, "UserPromptSubmit", r#""prompt":"<task-notification>\n<task-id>w1</task-id> <status>completed</status>""#);
        assert_eq!(s.status, Status::Working);
        ev(&mut s, 12, "Stop", r#""last_assistant_message":"All **done**.\nMore.","background_tasks":[{"id":"s1","type":"shell"},{"id":"m1","type":"monitor"},{"id":"m2","type":"monitor"}]"#);
        assert_eq!(s.status, Status::Idle);
        assert_eq!(s.activity(), "idle · 1 shell, 2 monitors running");
        assert_eq!(s.last_result.as_deref(), Some("All **done**. More."));
        // The report was not your prompt.
        assert_eq!(s.last_prompt.as_deref(), Some("go"));
        assert_eq!(s.busy_share(at(12), Duration::from_secs(12)), 8.0 / 12.0);
    }

    #[test]
    fn an_unknown_list_is_not_an_empty_one() {
        // Too big an event says nothing about tasks: go by what was seen.
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 1, "PreToolUse", r#""tool_name":"Agent","tool_use_id":"t1","tool_input":{"subagent_type":"Explore","run_in_background":true}"#);
        agent_ev(&mut s, 1, "a1", "Explore", "SubagentStart", "");
        ev(&mut s, 1, "PostToolUse", r#""tool_name":"Agent","tool_use_id":"t1","tool_response":{"status":"async_launched","agentId":"a1"}"#);
        ev(&mut s, 2, "Stop", "");
        assert_eq!(s.activity(), "waiting on 1 agent");
        agent_ev(&mut s, 3, "a1", "Explore", "SubagentStop", "");
        assert_eq!(s.status, Status::Idle);

        // Claude Code only says it's idle once no agent runs.
        ev(&mut s, 4, "Stop", TASKS);
        assert_eq!(s.status, Status::Background);
        ev(&mut s, 70, "Notification", r#""notification_type":"idle_prompt""#);
        assert_eq!(s.activity(), "idle · 1 shell running");

        // An empty one says that everything ended, seen or not.
        let mut s = started("claude-opus-5-6");
        agent_ev(&mut s, 1, "a1", "Explore", "SubagentStart", "");
        ev(&mut s, 2, "Stop", r#""background_tasks":[]"#);
        assert_eq!((s.status, s.running_subagents().count()), (Status::Idle, 0));
        // Unless it goes on working.
        agent_ev(&mut s, 3, "a1", "Explore", "PreToolUse", READ);
        assert_eq!((s.status, s.running_subagents().count()), (Status::Idle, 1));
    }

    #[test]
    fn nothing_leaves_a_session_waiting_for_ever() {
        // Random event sequences: whatever came before, an empty list or a long
        // silence ends the wait, and agents don't touch the main conversation.
        let main = [
            ("UserPromptSubmit", r#""prompt":"x""#),
            ("UserPromptSubmit", r#""prompt":"<task-notification><task-id>w1</task-id>""#),
            ("PreToolUse", READ),
            ("PostToolUse", READ),
            ("PreToolUse", ASK),
            ("PostToolUse", ASK),
            ("Stop", TASKS),
            ("Stop", ""),
            ("Stop", r#""background_tasks":[]"#),
            ("Interrupt", ""),
            ("StopFailure", r#""error":"server_error""#),
            ("PreCompact", r#""trigger":"auto""#),
            ("PostCompact", r#""trigger":"auto""#),
            ("Notification", r#""notification_type":"idle_prompt""#),
        ];
        let agent = [
            ("SubagentStart", ""),
            ("PreToolUse", READ),
            ("PostToolUse", READ),
            ("PreCompact", r#""trigger":"auto""#),
            ("SessionStart", r#""source":"compact","model":"claude-haiku-5-5""#),
            ("SubagentStop", TASKS),
            ("SubagentStop", ""),
            ("SubagentStop", r#""background_tasks":[]"#),
        ];
        let mut seed = 7u32;
        let mut pick = |n: usize| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as usize % n
        };
        let mut waited = 0;
        for _ in 0..400 {
            let mut s = started("claude-opus-5-6");
            for t in 1..25 {
                let before = (s.in_turn(), s.model_name(), s.running_tools.len(), s.compacting, s.attention.clone());
                if pick(2) == 0 {
                    let (name, fields) = main[pick(main.len())];
                    ev(&mut s, t, name, fields);
                } else {
                    let (name, fields) = agent[pick(agent.len())];
                    let status = s.status;
                    let (id, kind) = [("a1", "Explore"), ("a2", "Explore"), ("x1", WORKFLOW_AGENT)][pick(3)];
                    agent_ev(&mut s, t, id, kind, name, fields);
                    assert_eq!((s.in_turn(), s.model_name(), s.running_tools.len(), s.compacting, s.attention.clone()), before, "{name}");
                    assert!(s.status == status || name == "SubagentStop", "{name}: {status:?} became {:?}", s.status);
                }
            }
            waited += usize::from(s.status == Status::Background);
            let mut quiet = s.clone();
            quiet.mark_quiet(at(25 + 16 * 60), DEFAULT_STALE_AFTER);
            assert_ne!(quiet.status, Status::Background);
            ev(&mut s, 25, "Stop", r#""background_tasks":[]"#);
            assert_eq!((s.status, s.running_subagents().count(), s.workflow()), (Status::Idle, 0, None));
        }
        assert!(waited > 20, "the sequences got there: {waited}");
    }

    #[test]
    fn nothing_keeps_asking_for_ever() {
        let plan = r#""tool_name":"ExitPlanMode","tool_use_id":"p1","tool_input":{}"#;
        let prompt = format!(r#""prompt":"x",{V2}"#);
        let events = [
            ("UserPromptSubmit", prompt.as_str()),
            ("PreToolUse", READ),
            ("PostToolUse", READ),
            ("PreToolUse", ASK),
            ("PreToolUse", plan),
            ("PermissionRequest", READ),
            ("SubagentStart", ""),
            ("SubagentStop", TASKS),
            ("Stop", TASKS),
            ("Interrupt", ""),
            ("Notification", r#""notification_type":"elicitation_dialog""#),
            ("Notification", r#""notification_type":"permission_prompt""#),
        ];
        let mut seed = 11u32;
        let mut pick = |n: usize| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as usize % n
        };
        let mut asked = 0;
        for _ in 0..400 {
            let mut s = started("claude-opus-5-6");
            for t in 1..25 {
                let (name, fields) = events[pick(events.len())];
                match [None, Some(("a1", "Explore")), Some(("x1", WORKFLOW_AGENT))][pick(3)] {
                    Some((id, kind)) if name != "Interrupt" && name != "Stop" && name != "UserPromptSubmit" => agent_ev(&mut s, t, id, kind, name, fields),
                    _ => ev(&mut s, t, name, fields),
                }
            }
            asked += usize::from(s.status == Status::WaitingForInput);
            // Two, as a message may have been queued.
            for t in [25, 26] {
                ev(&mut s, t, "Stop", &format!(r#""background_tasks":[],{V2}"#));
            }
            assert_eq!((s.status, s.attention), (Status::Idle, None));
        }
        assert!(asked > 20, "the sequences got there: {asked}");
    }

    #[test]
    fn interrupted_is_idle_and_agents_run_on() {
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 1, "PreToolUse", r#""tool_name":"Agent","tool_use_id":"t1","tool_input":{"subagent_type":"Explore","run_in_background":true}"#);
        agent_ev(&mut s, 1, "a1", "Explore", "SubagentStart", "");
        agent_ev(&mut s, 1, "a2", "Plan", "SubagentStart", "");
        ev(&mut s, 2, "PreToolUse", r#""tool_name":"Bash","tool_use_id":"b1","tool_input":{"command":"sleep 9"}"#);
        ev(&mut s, 3, "Interrupt", r#""source":"user","reason":"stop","via":"terminal""#);
        assert_eq!((s.status, s.activity().as_str()), (Status::Idle, "interrupted"));
        assert!(s.running_tools.is_empty());
        assert_eq!(s.running_subagents().map(|a| a.agent_id.as_deref().unwrap()).collect::<Vec<_>>(), ["a1"]);
        // Late news of the interrupted tool doesn't start the turn again.
        ev(&mut s, 3, "PostToolUseFailure", r#""tool_name":"Bash","tool_use_id":"b1","is_interrupt":true"#);
        agent_ev(&mut s, 4, "a1", "Explore", "PreToolUse", READ);
        assert_eq!(s.status, Status::Idle);
        ev(&mut s, 5, "UserPromptSubmit", r#""prompt":"again""#);
        assert_eq!((s.status, s.interrupted), (Status::Working, false));
        // Also with agents that Claude Code listed before.
        ev(&mut s, 6, "Stop", TASKS);
        ev(&mut s, 7, "UserPromptSubmit", r#""prompt":"more""#);
        ev(&mut s, 8, "Interrupt", "");
        assert_eq!((s.status, s.waiting_on()), (Status::Idle, (2, 1)));
    }

    #[test]
    fn a_full_list_says_nothing_about_what_it_lacks() {
        let list = |n: usize| {
            let shells: Vec<String> = (0..n).map(|i| format!(r#"{{"id":"s{i}","type":"shell"}}"#)).collect();
            format!(r#""background_tasks":[{}]"#, shells.join(","))
        };
        for (n, running) in [(MAX_TASKS, 1), (3, 0)] {
            let mut s = started("claude-opus-5-6");
            agent_ev(&mut s, 1, "a1", "Explore", "SubagentStart", "");
            agent_ev(&mut s, 1, "w1", WORKFLOW_AGENT, "SubagentStart", "");
            ev(&mut s, 2, "Stop", &list(n));
            assert_eq!((s.running_subagents().count(), s.workflow().map_or(0, |w| w.running)), (running, running), "{n} listed");
        }
    }

    #[test]
    fn idle_compaction_leaves_the_session_idle() {
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 1, "Stop", r#""background_tasks":[]"#);
        ev(&mut s, 100, "PreCompact", r#""trigger":"auto""#);
        assert_eq!((s.status, s.activity().as_str(), s.in_turn()), (Status::Working, "compacting", false));
        ev(&mut s, 110, "PostCompact", r#""trigger":"auto""#);
        ev(&mut s, 110, "SessionStart", r#""source":"compact""#);
        assert_eq!(s.status, Status::Idle);
        // In the middle of a turn, the turn goes on.
        ev(&mut s, 120, "UserPromptSubmit", r#""prompt":"go""#);
        ev(&mut s, 121, "PreCompact", r#""trigger":"auto""#);
        ev(&mut s, 130, "PostCompact", r#""trigger":"auto""#);
        assert_eq!((s.status, s.activity().as_str()), (Status::Working, "thinking"));
    }

    #[test]
    fn a_subagents_events_are_its_own() {
        let mut s = started("claude-opus-5-6");
        agent_ev(&mut s, 1, "a1", "Explore", "SubagentStart", "");
        agent_ev(&mut s, 2, "a1", "Explore", "PreCompact", r#""trigger":"auto""#);
        assert!(!s.compacting);
        assert_eq!(s.subagents[0].activity.as_deref(), Some("compacting"));
        agent_ev(&mut s, 3, "a1", "Explore", "SessionStart", r#""source":"compact","model":"claude-haiku-5-5","cwd":"/tmp/worktree","permission_mode":"bypassPermissions""#);
        assert_eq!(s.model_name().as_deref(), Some("Opus 5.6"));
        assert_eq!((s.cwd.as_deref(), s.skip_permissions), (Some("/tmp/worktree"), false), "a directory only when none is known");
        ev(&mut s, 4, "PreToolUse", &format!(r#"{READ},"cwd":"/src""#));
        agent_ev(&mut s, 4, "a1", "Explore", "PreToolUse", &format!(r#"{READ},"cwd":"/tmp/worktree""#));
        assert_eq!(s.cwd.as_deref(), Some("/src"));

        // One nterm never saw start gets a row, and one without a type doesn't.
        agent_ev(&mut s, 5, "a9", "Plan", "PreToolUse", &READ.replace("r1", "r9"));
        ev(&mut s, 5, "PreToolUse", &format!(r#""agent_id":"internal",{}"#, READ.replace("r1", "r10")));
        assert_eq!(s.running_tools.len(), 1);
        assert_eq!(s.subagents.iter().map(|a| a.label()).collect::<Vec<_>>(), ["Explore", "Plan"]);

        // An agent's own agent is described, and tied to it.
        let call = r#""tool_name":"Agent","tool_use_id":"n1","tool_input":{"description":"Look closer","subagent_type":"Explore"}"#;
        agent_ev(&mut s, 6, "a9", "Plan", "PreToolUse", call);
        agent_ev(&mut s, 6, "a10", "Explore", "SubagentStart", "");
        let nested = s.subagents.last().unwrap();
        assert_eq!((nested.agent_id.as_deref(), nested.parent.as_deref(), nested.label()), (Some("a10"), Some("a9"), "Look closer"));
        agent_ev(&mut s, 7, "a9", "Plan", "PostToolUse", &format!(r#"{call},"tool_response":{{"status":"completed","agentId":"a10"}}"#));
        assert!(s.subagents.last().unwrap().finished);

        // It runs on with the one that started it, though only that is listed.
        agent_ev(&mut s, 8, "a9", "Plan", "PreToolUse", &call.replace("n1", "n2"));
        agent_ev(&mut s, 8, "a11", "Explore", "SubagentStart", "");
        ev(&mut s, 9, "Stop", r#""background_tasks":[{"id":"a9","type":"subagent"}]"#);
        assert_eq!(s.running_subagents().map(|a| a.agent_id.as_deref().unwrap()).collect::<Vec<_>>(), ["a9", "a11"]);
    }

    #[test]
    fn running_agents_are_never_pruned() {
        let mut s = started("claude-opus-5-6");
        for i in 0..40 {
            agent_ev(&mut s, 1, &format!("a{i}"), "Explore", "SubagentStart", "");
        }
        assert_eq!(s.running_subagents().count(), 40);
        for i in 0..40 {
            agent_ev(&mut s, 2, &format!("a{i}"), "Explore", "SubagentStop", "");
        }
        assert_eq!(s.subagents.len(), MAX_SUBAGENTS);
    }

    #[test]
    fn workflow_agents_are_counted() {
        let mut s = started("claude-opus-5-6");
        for i in 0..72 {
            agent_ev(&mut s, 1, &format!("w{i}"), WORKFLOW_AGENT, "SubagentStart", "");
        }
        assert_eq!(s.workflow().unwrap().label(), "workflow: 72 running");
        assert!(s.subagents.is_empty());
        assert_eq!(s.summary(), "✳ Opus 5.6 · thinking · 72 agents");
        ev(&mut s, 2, "Stop", TASKS);
        for i in 0..69 {
            agent_ev(&mut s, 3, &format!("w{i}"), WORKFLOW_AGENT, "SubagentStop", TASKS);
        }
        agent_ev(&mut s, 4, "w70", WORKFLOW_AGENT, "PreToolUse", READ);
        assert_eq!(s.workflow().unwrap().label(), "workflow docs-check: 3 running, 69 done");
        assert_eq!(s.status, Status::Background);

        // It's over, and the next one counts from the start.
        ev(&mut s, 5, "UserPromptSubmit", r#""prompt":"<task-notification>\n<task-id>w1</task-id>""#);
        assert_eq!(s.workflow(), None);
        agent_ev(&mut s, 6, "z1", WORKFLOW_AGENT, "SubagentStart", "");
        assert_eq!(s.workflow().unwrap().label(), "workflow: 1 running");
        ev(&mut s, 7, "Stop", r#""background_tasks":[]"#);
        assert_eq!((s.workflow(), s.status), (None, Status::Idle));
    }

    #[test]
    fn quiet_is_marked_and_undone() {
        let quarter = 15 * 60;
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 0, "PreToolUse", READ);
        s.mark_quiet(at(60), DEFAULT_STALE_AFTER);
        assert_eq!(s.no_news, None);
        // The computer slept: the strip shows the first quarter as work, no more.
        s.mark_quiet(at(3600), DEFAULT_STALE_AFTER);
        assert_eq!(s.activity(), "no news for 1h00m");
        assert_eq!(s.busy_share(at(3600), Duration::from_secs(3600)), 0.25);
        s.mark_quiet(at(3660), DEFAULT_STALE_AFTER);
        assert_eq!(s.activity(), "no news for 1h01m");
        ev(&mut s, 3700, "PostToolUse", READ);
        assert_eq!((s.status, s.no_news), (Status::Working, None));
        assert_eq!(s.timeline.back(), Some(&(at(3700), Status::Working)));

        // Background work that went silent stops counting until it's heard of.
        ev(&mut s, 3701, "Stop", TASKS);
        s.mark_quiet(at(3701 + quarter + 60), DEFAULT_STALE_AFTER);
        assert_eq!((s.status, s.activity().as_str()), (Status::Idle, "no news for 16m"));
        s.mark_quiet(at(3701 + 2 * quarter), DEFAULT_STALE_AFTER);
        assert_eq!(s.activity(), "no news for 30m");
        agent_ev(&mut s, 6000, "a1", "Explore", "PreToolUse", READ);
        assert_eq!(s.status, Status::Background);

        // You may be away for hours.
        ev(&mut s, 6001, "PreToolUse", ASK);
        s.mark_quiet(at(60_000), DEFAULT_STALE_AFTER);
        assert_eq!((s.status, s.no_news), (Status::WaitingForInput, None));
    }

    #[test]
    fn usage_limit_waits() {
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 1, "StopFailure", r#""error":"rate_limit","error_details":"429 Too Many Requests""#);
        assert_eq!((s.status, s.activity().as_str()), (Status::Idle, "error: rate_limit"));
        assert_eq!(s.error_text().as_deref(), Some("rate_limit: 429 Too Many Requests"));
        ev(&mut s, 2, "Notification", r#""notification_type":"quota_auto_resume_stale""#);
        assert_eq!((s.status, s.activity().as_str()), (Status::WaitingForInput, "Limit reset: press Enter"));
        // It's the main conversation that waits, whatever agents do.
        agent_ev(&mut s, 2, "a1", "Explore", "PreToolUse", READ);
        assert_eq!(s.status, Status::WaitingForInput);
        ev(&mut s, 3, "Notification", r#""notification_type":"quota_auto_resume_fired""#);
        assert_eq!((s.status, s.last_error.as_deref()), (Status::Working, None));
        ev(&mut s, 4, "StopFailure", r#""error":"rate_limit","last_assistant_message":"API Error: Rate limit reached""#);
        assert_eq!(s.error_text().as_deref(), Some("rate_limit: API Error: Rate limit reached"));
        ev(&mut s, 5, "Notification", r#""notification_type":"quota_auto_resume_disabled""#);
        assert_eq!((s.status, s.error_text().as_deref()), (Status::Idle, Some("rate_limit: Claude won't continue by itself")));
        ev(&mut s, 6, "UserPromptSubmit", r#""prompt":"go""#);
        assert_eq!(s.error_text(), None);
    }

    #[test]
    fn effort_comes_from_the_status_line() {
        let status = |rest: &str| format!(r#""statusline":{{"model":{{"id":"claude-opus-5-6","display_name":"Opus 5.6"}}{rest}}}"#);
        let mut s = started("claude-opus-5-6");
        assert_eq!(s.model_and_effort().as_deref(), Some("Opus 5.6"));
        // No status line yet: the turn's own level will do, an agent's won't.
        ev(&mut s, 1, "PreToolUse", &format!(r#"{READ},"effort":{{"level":"high"}}"#));
        agent_ev(&mut s, 2, "a1", "Explore", "PreToolUse", &format!(r#"{READ},"effort":{{"level":"low"}},"model":"claude-haiku-5-5""#));
        assert_eq!(s.effort(), Some("high"));
        // The status line knows better: a skill may have raised the turn's.
        let sl = status(r#","effort":{"level":"medium"},"fast_mode":true,"saved_at":1800000000,"rate_limits":{"five_hour":{"used_percentage":9}},"prompt_cache":{"expires_at":1800000060}"#);
        ev(&mut s, 3, "PostToolUse", &format!(r#"{READ},"effort":{{"level":"max"}},{sl}"#));
        assert_eq!(s.model_and_effort().as_deref(), Some("Opus 5.6 · medium · fast"));
        let (limits, seen) = s.rate_limits.unwrap();
        assert_eq!((limits.five_hour.unwrap().used_percentage, seen), (Some(9.0), at(0)));
        assert!(!s.cache_cold(at(59)) && s.cache_cold(at(60)));

        assert_eq!(s.agent_difference(&s.subagents[0]).as_deref(), Some("Haiku 5.5 · low"));
        agent_ev(&mut s, 4, "a2", "Plan", "PreToolUse", &format!(r#"{READ},"effort":{{"level":"medium"}},"model":"claude-opus-5-6[1m]""#));
        assert_eq!(s.agent_difference(&s.subagents[1]), None);

        // A model without effort.
        ev(&mut s, 5, "Stop", r#""statusline":{"model":{"id":"claude-haiku-5-5","display_name":"Haiku 5.5"},"saved_at":1800000004}"#);
        assert_eq!(s.model_and_effort().as_deref(), Some("Haiku 5.5"));
    }

    #[test]
    fn clear_keeps_the_strip_and_a_restart_drops_the_flags() {
        let mut s = started("claude-opus-5-6");
        ev(&mut s, 0, "UserPromptSubmit", r#""prompt":"go","permission_mode":"bypassPermissions""#);
        let mut restarted = s.clone();
        // Replaced in the middle of a turn, without a SessionEnd.
        feed(&mut s, 600, r#"{"session_id":"s2","hook_event_name":"SessionStart","source":"clear"}"#);
        assert_eq!((s.status, s.skip_permissions, s.permission_mode.as_deref()), (Status::Idle, true, Some("bypassPermissions")));
        assert_eq!(s.busy_share(at(1200), Duration::from_secs(1200)), 0.5, "idle since the clear");
        // After Ctrl+C, `claude` again: a new process, with flags of its own.
        feed(&mut restarted, 600, r#"{"session_id":"s2","hook_event_name":"SessionStart","source":"startup"}"#);
        assert_eq!((restarted.skip_permissions, restarted.permission_mode), (false, None));
    }
}
