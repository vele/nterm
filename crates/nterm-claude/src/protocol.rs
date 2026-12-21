//! The wire format between the hook script and nterm.
//!
//! The hook script answers each Claude Code hook with
//! `{"terminalSequence": "ESC ] 777 ; nterm-claude ; <base64 JSON> BEL"}` and
//! Claude Code writes that sequence to its terminal. (Hooks have no controlling
//! terminal, so they can't write to `/dev/tty` themselves, and Claude Code only
//! passes through OSC 0/1/2/9/99/777 and BEL, so OSC 1337 is not an option.)
//! OSC 777 follows the urxvt convention of naming an extension in its first
//! field; terminals that don't know `nterm-claude` ignore it.
//!
//! The JSON is the hook's stdin JSON, trimmed by the script to the fields nterm
//! needs (see `scripts/nterm-hook.sh`), plus two optional objects the script
//! adds: `statusline` (a snapshot from nterm's status line command: model,
//! effort, cost, context use, plan limits) and `usage` (the last token usage
//! from the transcript), and `wsl_distro` (`$WSL_DISTRO_NAME`) and
//! `hook_version` ([`crate::install::HOOK_VERSION`] of the hook that sent it).
//!
//! Decoding is lenient: unknown events, unknown fields and fields of an
//! unexpected type are skipped rather than failing the whole message.

use std::fmt;

use base64::Engine as _;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

use crate::transcript::TranscriptUsage;

/// The OSC number the hook script uses.
pub const OSC_NUMBER: u32 = 777;

/// The first field of the OSC payload that marks it as nterm-claude's.
pub const OSC_PREFIX: &str = "nterm-claude";

/// The largest OSC payload (bytes between `ESC ]` and the terminator) the
/// scanner must accept. Claude Code rejects a `terminalSequence` over 4096
/// bytes, and the hook script keeps its base64 under 4000 bytes.
pub const MAX_OSC_LEN: usize = 4096;

const BASE64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_encode_padding(true)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Why an OSC payload couldn't be decoded.
#[derive(Debug)]
pub enum DecodeError {
    /// The payload doesn't start with `nterm-claude;`: it belongs to someone else.
    NotOurs,
    /// The data after the prefix isn't valid base64.
    Base64(base64::DecodeError),
    /// The decoded bytes aren't JSON.
    Json(serde_json::Error),
    /// The JSON isn't an object.
    NotAnObject,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotOurs => write!(f, "not an {OSC_PREFIX} payload"),
            Self::Base64(e) => write!(f, "bad base64: {e}"),
            Self::Json(e) => write!(f, "bad JSON: {e}"),
            Self::NotAnObject => write!(f, "JSON is not an object"),
        }
    }
}

impl std::error::Error for DecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Base64(e) => Some(e),
            Self::Json(e) => Some(e),
            _ => None,
        }
    }
}

/// One decoded hook message: the event plus the fields every event carries.
#[derive(Debug, Clone, PartialEq)]
pub struct HookMessage {
    /// The version of the hook that sent this; hooks from before versions were
    /// sent count as 1.
    pub hook_version: u32,
    /// The event and its event-specific fields.
    pub event: HookEvent,
    /// Claude Code's session id.
    pub session_id: Option<String>,
    /// Claude Code's working directory when the hook ran.
    pub cwd: Option<String>,
    /// Path of the session transcript (JSONL), as seen by Claude Code.
    pub transcript_path: Option<String>,
    /// `default`, `plan`, `acceptEdits`, `auto`, `dontAsk` or `bypassPermissions`.
    pub permission_mode: Option<String>,
    /// Set when the hook fired inside a subagent (or teammate).
    pub agent_id: Option<String>,
    /// The subagent's type, such as `Explore`, or the `--agent` name.
    pub agent_type: Option<String>,
    /// The model the event ran on; inside a subagent, that subagent's.
    pub model: Option<String>,
    /// The effort level in force (`low` to `max`); inside a subagent, that
    /// subagent's. Only events of a running turn have it.
    pub effort: Option<String>,
    /// `$WSL_DISTRO_NAME` where the hook ran, if inside WSL.
    pub wsl_distro: Option<String>,
    /// The latest status line snapshot, when nterm's status line is installed.
    pub statusline: Option<StatusLine>,
    /// The latest main-conversation token usage from the transcript.
    pub usage: Option<TranscriptUsage>,
}

/// A Claude Code hook event, with the fields nterm uses.
#[derive(Debug, Clone, PartialEq)]
pub enum HookEvent {
    /// A session started (`source`: startup, resume, clear, compact, fork).
    SessionStart {
        source: Option<String>,
        /// Model id, such as `claude-opus-5`; not always present.
        model: Option<String>,
        session_title: Option<String>,
    },
    /// The session ended (`reason`: clear, resume, logout, prompt_input_exit, other).
    SessionEnd { reason: Option<String> },
    /// The user submitted a prompt.
    UserPromptSubmit { prompt: String },
    /// A tool is about to run.
    PreToolUse(ToolCall),
    /// Claude Code is about to ask the user for permission to run a tool.
    PermissionRequest(ToolCall),
    /// A tool finished successfully.
    PostToolUse {
        call: ToolCall,
        response: Option<ToolResponse>,
    },
    /// A tool failed.
    PostToolUseFailure {
        call: ToolCall,
        error: Option<String>,
        is_interrupt: bool,
    },
    /// Claude Code raised a notification (`permission_prompt`, `idle_prompt`, ...).
    Notification {
        notification_type: Option<String>,
        message: Option<String>,
        title: Option<String>,
    },
    /// A subagent started; its id and type are in [`HookMessage::agent_id`]
    /// and [`HookMessage::agent_type`].
    SubagentStart,
    /// A subagent finished; id and type as for [`HookEvent::SubagentStart`].
    SubagentStop {
        /// The whole session's work in flight, as for [`HookEvent::Stop`].
        background_tasks: Option<Vec<BackgroundTask>>,
    },
    /// The main agent finished its turn.
    Stop {
        /// Work still in flight (background shells, subagents, ...). `None`
        /// means it wasn't reported, not that there is none.
        background_tasks: Option<Vec<BackgroundTask>>,
        /// Wakeups the session has scheduled, if reported.
        session_crons: Option<Vec<SessionCron>>,
        /// The start of Claude's final message.
        last_message: Option<String>,
    },
    /// The turn ended because of an API error (`rate_limit`, `server_error`, ...).
    StopFailure {
        error: Option<String>,
        details: Option<String>,
        /// The error as the conversation shows it.
        message: Option<String>,
    },
    /// The turn was interrupted; no Stop follows.
    Interrupt {
        /// `user`, `session` (another Claude session) or `system`.
        source: Option<String>,
        /// `stop`, `permission_denied`, `rewind` or `other`.
        reason: Option<String>,
        /// `terminal` or `client`.
        via: Option<String>,
    },
    /// Compaction is about to run (`trigger`: manual or auto).
    PreCompact { trigger: Option<String> },
    /// Compaction finished.
    PostCompact { trigger: Option<String> },
    /// The session's model changed.
    PostModelSwitch {
        from_model: Option<String>,
        to_model: Option<String>,
    },
    /// The working directory changed.
    CwdChanged { new_cwd: Option<String> },
    /// A bare status line JSON (no `hook_event_name`); its data is in
    /// [`HookMessage::statusline`].
    StatusLine,
    /// Any other event, by name.
    Other { name: String },
}

impl HookEvent {
    /// The hook event name, as Claude Code spells it.
    pub fn name(&self) -> &str {
        match self {
            Self::SessionStart { .. } => "SessionStart",
            Self::SessionEnd { .. } => "SessionEnd",
            Self::UserPromptSubmit { .. } => "UserPromptSubmit",
            Self::PreToolUse(_) => "PreToolUse",
            Self::PermissionRequest(_) => "PermissionRequest",
            Self::PostToolUse { .. } => "PostToolUse",
            Self::PostToolUseFailure { .. } => "PostToolUseFailure",
            Self::Notification { .. } => "Notification",
            Self::SubagentStart => "SubagentStart",
            Self::SubagentStop { .. } => "SubagentStop",
            Self::Stop { .. } => "Stop",
            Self::StopFailure { .. } => "StopFailure",
            Self::Interrupt { .. } => "Interrupt",
            Self::PreCompact { .. } => "PreCompact",
            Self::PostCompact { .. } => "PostCompact",
            Self::PostModelSwitch { .. } => "PostModelSwitch",
            Self::CwdChanged { .. } => "CwdChanged",
            Self::StatusLine => "StatusLine",
            Self::Other { name } => name,
        }
    }
}

/// A tool call, as tool events describe it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolCall {
    /// `Bash`, `Edit`, `Agent`, `mcp__server__tool`, ...
    pub tool_name: String,
    /// Pairs PreToolUse with PostToolUse; absent on PermissionRequest.
    pub tool_use_id: Option<String>,
    /// The tool's arguments (trimmed by the hook script); `Null` if absent.
    pub tool_input: Value,
}

impl ToolCall {
    /// A string argument of the tool, such as `command` or `file_path`.
    pub fn input_str(&self, key: &str) -> Option<&str> {
        self.tool_input.get(key)?.as_str()
    }

    /// Whether this call starts a subagent (`Agent`, formerly `Task`).
    pub fn is_agent(&self) -> bool {
        matches!(self.tool_name.as_str(), "Agent" | "Task")
    }

    /// What `AskUserQuestion` asks, as far as the hook could forward it: the
    /// options, then the later questions, are left out when they don't fit.
    pub fn questions(&self) -> Vec<Question> {
        let questions = self.tool_input.get("questions").and_then(Value::as_array);
        questions.into_iter().flatten().filter_map(|q| Question::deserialize(q).ok()).collect()
    }
}

/// One question of an `AskUserQuestion` call.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct Question {
    #[serde(deserialize_with = "lenient")]
    pub question: Option<String>,
    /// A label of a word or two.
    #[serde(deserialize_with = "lenient")]
    pub header: Option<String>,
    #[serde(rename = "multiSelect", deserialize_with = "lenient")]
    pub multi_select: bool,
    #[serde(deserialize_with = "lenient")]
    pub options: Vec<QuestionOption>,
}

/// One answer a [`Question`] offers.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct QuestionOption {
    pub label: String,
}

/// The parts of a PostToolUse `tool_response` nterm reads.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolResponse {
    /// For `Agent`: `completed`, or `async_launched` for a background subagent.
    pub status: Option<String>,
    /// For `Agent`: the subagent run's id (`agentId`).
    pub agent_id: Option<String>,
}

/// One entry of Stop's `background_tasks`.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct BackgroundTask {
    pub id: Option<String>,
    /// `shell`, `subagent`, `monitor`, `workflow`, `teammate`, ...
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub status: Option<String>,
    pub description: Option<String>,
    pub agent_type: Option<String>,
    /// For `workflow`: the workflow's name.
    pub name: Option<String>,
}

/// One entry of Stop's `session_crons`: a prompt the session will send itself.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct SessionCron {
    pub id: Option<String>,
    /// A cron expression, such as `0 9 * * 1-5`.
    pub schedule: Option<String>,
    /// `false` for a wakeup that fires once.
    pub recurring: Option<bool>,
}

/// The status line JSON fields nterm uses. Deserializes from the full status
/// line JSON as well as from the hook script's snapshot.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct StatusLine {
    pub session_id: Option<String>,
    pub session_name: Option<String>,
    pub cwd: Option<String>,
    pub model: Option<ModelInfo>,
    pub cost: Option<Cost>,
    pub context_window: Option<ContextWindow>,
    /// The session's effort level; absent when the model has none.
    #[serde(deserialize_with = "lenient")]
    pub effort: Option<Effort>,
    #[serde(deserialize_with = "lenient")]
    pub fast_mode: Option<bool>,
    /// The claude.ai plan's limits, as of the session's last response.
    #[serde(deserialize_with = "lenient")]
    pub rate_limits: Option<RateLimits>,
    #[serde(deserialize_with = "lenient")]
    pub prompt_cache: Option<PromptCache>,
    /// When nterm's status line saved this, in Unix seconds.
    #[serde(deserialize_with = "lenient")]
    pub saved_at: Option<u64>,
}

/// `effort` in the status line JSON and in hook events.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct Effort {
    /// `low`, `medium`, `high`, `xhigh` or `max`.
    pub level: Option<String>,
}

/// `rate_limits` in the status line JSON. Claude Code drops a window once it
/// has reset.
#[derive(Debug, Clone, Copy, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct RateLimits {
    pub five_hour: Option<RateWindow>,
    pub seven_day: Option<RateWindow>,
}

/// One window of [`RateLimits`].
#[derive(Debug, Clone, Copy, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct RateWindow {
    /// 0 to 100.
    pub used_percentage: Option<f64>,
    /// In Unix seconds.
    pub resets_at: Option<f64>,
}

/// `prompt_cache` in the status line JSON: the main conversation's cache.
#[derive(Debug, Clone, Copy, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct PromptCache {
    /// When the cached conversation goes cold, in Unix seconds.
    pub expires_at: Option<f64>,
    /// Tokens the next request writes again once it has.
    pub recache_tokens_if_cold: Option<u64>,
}

/// `model` in the status line JSON.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct ModelInfo {
    /// Such as `claude-opus-5-5`.
    pub id: Option<String>,
    /// Such as `Opus`.
    pub display_name: Option<String>,
}

/// `cost` in the status line JSON.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Cost {
    /// Estimated session cost at list price.
    pub total_cost_usd: Option<f64>,
    pub total_duration_ms: Option<u64>,
    pub total_lines_added: Option<u64>,
    pub total_lines_removed: Option<u64>,
}

/// `context_window` in the status line JSON.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct ContextWindow {
    /// Percentage of the auto-compact window in use; `null` early on.
    pub used_percentage: Option<f64>,
    pub context_window_size: Option<u64>,
    /// Input tokens (cache reads and writes included) of the last response.
    pub total_input_tokens: Option<u64>,
}

/// Whether an OSC payload (with or without a leading `777;`/`1337;`) is ours.
pub fn is_ours(payload: &[u8]) -> bool {
    strip_prefix(payload).is_some()
}

/// Decodes an OSC payload: `nterm-claude;<base64>`, optionally preceded by
/// the OSC number (`777;` or `1337;`).
pub fn decode_payload(payload: &[u8]) -> Result<HookMessage, DecodeError> {
    let data = strip_prefix(payload).ok_or(DecodeError::NotOurs)?;
    let data: Vec<u8> = data
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let json = BASE64.decode(data).map_err(DecodeError::Base64)?;
    parse_json(&String::from_utf8_lossy(&json))
}

/// Parses a hook's (or the status line's) JSON into a [`HookMessage`].
pub fn parse_json(json: &str) -> Result<HookMessage, DecodeError> {
    match serde_json::from_str(json).map_err(DecodeError::Json)? {
        Value::Object(map) => Ok(from_map(&map)),
        _ => Err(DecodeError::NotAnObject),
    }
}

/// The OSC payload for `json`: `nterm-claude;<base64>`.
pub fn encode_payload(json: &[u8]) -> String {
    format!("{OSC_PREFIX};{}", BASE64.encode(json))
}

/// The full OSC sequence for `json`, as the hook script makes Claude Code
/// emit it: `ESC ] 777 ; nterm-claude ; <base64> BEL`.
pub fn encode_osc(json: &[u8]) -> Vec<u8> {
    format!("\x1b]{OSC_NUMBER};{}\x07", encode_payload(json)).into_bytes()
}

fn strip_prefix(payload: &[u8]) -> Option<&[u8]> {
    let rest = payload
        .strip_prefix(b"777;")
        .or_else(|| payload.strip_prefix(b"1337;"))
        .unwrap_or(payload);
    rest.strip_prefix(OSC_PREFIX.as_bytes())?.strip_prefix(b";")
}

fn str_of(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)?.as_str().map(str::to_owned)
}

fn typed<T: for<'de> Deserialize<'de>>(map: &Map<String, Value>, key: &str) -> Option<T> {
    let value = map.get(key)?;
    if value.is_null() {
        return None;
    }
    T::deserialize(value).ok()
}

/// A field that is left at its default when it has an unexpected type, so that
/// one odd field doesn't lose the rest of the object.
fn lenient<'de, D: Deserializer<'de>, T: for<'a> Deserialize<'a> + Default>(d: D) -> Result<T, D::Error> {
    let value = Value::deserialize(d)?;
    Ok(T::deserialize(value).unwrap_or_default())
}

fn tool_call(map: &Map<String, Value>) -> ToolCall {
    ToolCall {
        tool_name: str_of(map, "tool_name").unwrap_or_default(),
        tool_use_id: str_of(map, "tool_use_id"),
        tool_input: map.get("tool_input").cloned().unwrap_or(Value::Null),
    }
}

fn from_map(map: &Map<String, Value>) -> HookMessage {
    let name = str_of(map, "hook_event_name");
    let mut statusline: Option<StatusLine> = typed(map, "statusline");

    let event = match name.as_deref() {
        Some("SessionStart") => HookEvent::SessionStart {
            source: str_of(map, "source"),
            model: str_of(map, "model"),
            session_title: str_of(map, "session_title"),
        },
        Some("SessionEnd") => HookEvent::SessionEnd {
            reason: str_of(map, "reason"),
        },
        Some("UserPromptSubmit") => HookEvent::UserPromptSubmit {
            prompt: str_of(map, "prompt").unwrap_or_default(),
        },
        Some("PreToolUse") => HookEvent::PreToolUse(tool_call(map)),
        Some("PermissionRequest") => HookEvent::PermissionRequest(tool_call(map)),
        Some("PostToolUse") => HookEvent::PostToolUse {
            call: tool_call(map),
            response: map
                .get("tool_response")
                .and_then(Value::as_object)
                .map(|r| ToolResponse {
                    status: str_of(r, "status"),
                    agent_id: str_of(r, "agentId"),
                }),
        },
        Some("PostToolUseFailure") => HookEvent::PostToolUseFailure {
            call: tool_call(map),
            error: str_of(map, "error"),
            is_interrupt: map
                .get("is_interrupt")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        Some("Notification") => HookEvent::Notification {
            notification_type: str_of(map, "notification_type"),
            message: str_of(map, "message"),
            title: str_of(map, "title"),
        },
        Some("SubagentStart") => HookEvent::SubagentStart,
        Some("SubagentStop") => HookEvent::SubagentStop {
            background_tasks: typed(map, "background_tasks"),
        },
        Some("Stop") => HookEvent::Stop {
            background_tasks: typed(map, "background_tasks"),
            session_crons: typed(map, "session_crons"),
            last_message: str_of(map, "last_assistant_message"),
        },
        Some("StopFailure") => HookEvent::StopFailure {
            error: str_of(map, "error"),
            details: str_of(map, "error_details"),
            message: str_of(map, "last_assistant_message"),
        },
        Some("Interrupt") => HookEvent::Interrupt {
            source: str_of(map, "source"),
            reason: str_of(map, "reason"),
            via: str_of(map, "via"),
        },
        Some("PreCompact") => HookEvent::PreCompact {
            trigger: str_of(map, "trigger"),
        },
        Some("PostCompact") => HookEvent::PostCompact {
            trigger: str_of(map, "trigger"),
        },
        Some("PostModelSwitch") => HookEvent::PostModelSwitch {
            from_model: str_of(map, "from_model"),
            to_model: str_of(map, "to_model"),
        },
        Some("CwdChanged") => HookEvent::CwdChanged {
            new_cwd: str_of(map, "new_cwd"),
        },
        Some(other) => HookEvent::Other {
            name: other.to_owned(),
        },
        None if map.get("model").is_some_and(Value::is_object) => {
            // A status line JSON on its own.
            statusline = StatusLine::deserialize(&Value::Object(map.clone())).ok();
            HookEvent::StatusLine
        }
        None => HookEvent::Other {
            name: String::new(),
        },
    };

    HookMessage {
        hook_version: map.get("hook_version").and_then(Value::as_u64).map_or(1, |v| v as u32),
        event,
        session_id: str_of(map, "session_id"),
        cwd: str_of(map, "cwd"),
        transcript_path: str_of(map, "transcript_path"),
        permission_mode: str_of(map, "permission_mode"),
        agent_id: str_of(map, "agent_id").filter(|s| !s.is_empty()),
        agent_type: str_of(map, "agent_type").filter(|s| !s.is_empty()),
        model: str_of(map, "model"),
        effort: typed::<Effort>(map, "effort").and_then(|e| e.level),
        wsl_distro: str_of(map, "wsl_distro"),
        statusline,
        usage: typed(map, "usage"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Examples from https://code.claude.com/docs/en/hooks.
    const PRE_TOOL_USE: &str = r#"{
      "session_id": "abc123",
      "prompt_id": "550e8400-e29b-41d4-a716-446655440000",
      "transcript_path": "/home/user/.claude/projects/.../transcript.jsonl",
      "cwd": "/home/user/my-project",
      "scratchpad_dir": "/tmp/claude-1000/-home-user-my-project/abc123/scratchpad",
      "permission_mode": "default",
      "hook_event_name": "PreToolUse",
      "tool_name": "Bash",
      "tool_input": {
        "command": "npm test",
        "description": "Run test suite",
        "timeout": 120000,
        "run_in_background": false
      },
      "tool_use_id": "toolu_01ABC123..."
    }"#;

    const SUBAGENT_STOP: &str = r#"{
      "session_id": "abc123",
      "transcript_path": "~/.claude/projects/.../abc123.jsonl",
      "cwd": "/Users/...",
      "permission_mode": "default",
      "hook_event_name": "SubagentStop",
      "stop_hook_active": false,
      "agent_id": "def456",
      "agent_type": "Explore",
      "agent_transcript_path": "~/.claude/projects/.../abc123/subagents/agent-def456.jsonl",
      "last_assistant_message": "Analysis complete. Found 3 potential issues...",
      "background_tasks": [],
      "session_crons": []
    }"#;

    const STOP: &str = r#"{
      "session_id": "abc123",
      "transcript_path": "~/.claude/projects/.../00893aaf-19fa-41d2-8238-13269b9b3ca0.jsonl",
      "cwd": "/Users/...",
      "permission_mode": "default",
      "hook_event_name": "Stop",
      "stop_hook_active": true,
      "last_assistant_message": "I've completed the refactoring. Here's a summary...",
      "background_tasks": [
        {
          "id": "task-001",
          "type": "shell",
          "status": "running",
          "description": "tail logs",
          "command": "tail -f /var/log/syslog"
        }
      ],
      "session_crons": [
        { "id": "cron-001", "schedule": "0 9 * * 1-5", "recurring": true, "prompt": "check the build" }
      ]
    }"#;

    const STATUS_LINE: &str = r#"{
      "cwd": "/current/working/directory",
      "session_id": "abc123...",
      "session_name": "my-session",
      "transcript_path": "/path/to/transcript.jsonl",
      "model": { "id": "claude-opus-5-5", "display_name": "Opus" },
      "workspace": { "current_dir": "/current/working/directory", "added_dirs": [] },
      "version": "2.1.90",
      "cost": { "total_cost_usd": 0.01234, "total_duration_ms": 45000,
                "total_api_duration_ms": 2300, "total_lines_added": 156, "total_lines_removed": 23 },
      "context_window": { "total_input_tokens": 15500, "total_output_tokens": 1200,
        "context_window_size": 200000, "used_percentage": 8, "remaining_percentage": 92,
        "current_usage": { "input_tokens": 8500, "output_tokens": 1200,
          "cache_creation_input_tokens": 5000, "cache_read_input_tokens": 2000 } },
      "exceeds_200k_tokens": false
    }"#;

    fn round_trip(json: &str) -> HookMessage {
        let osc = encode_osc(json.as_bytes());
        assert!(osc.starts_with(b"\x1b]777;nterm-claude;"));
        assert_eq!(osc.last(), Some(&0x07));
        // What the OSC scanner hands over: the bytes between `ESC ]` and BEL.
        let body = &osc[2..osc.len() - 1];
        assert!(body.len() <= MAX_OSC_LEN);
        let from_body = decode_payload(body).unwrap();
        let from_payload = decode_payload(&body[4..]).unwrap();
        assert_eq!(from_body, from_payload);
        from_body
    }

    #[test]
    fn pre_tool_use() {
        let msg = round_trip(PRE_TOOL_USE);
        assert_eq!(msg.session_id.as_deref(), Some("abc123"));
        assert_eq!(msg.cwd.as_deref(), Some("/home/user/my-project"));
        assert_eq!(msg.permission_mode.as_deref(), Some("default"));
        let HookEvent::PreToolUse(call) = msg.event else {
            panic!("wrong event: {:?}", msg.event)
        };
        assert_eq!(call.tool_name, "Bash");
        assert_eq!(call.tool_use_id.as_deref(), Some("toolu_01ABC123..."));
        assert_eq!(call.input_str("command"), Some("npm test"));
    }

    #[test]
    fn subagent_stop_and_stop() {
        let msg = round_trip(SUBAGENT_STOP);
        assert_eq!(msg.event, HookEvent::SubagentStop { background_tasks: Some(Vec::new()) });
        assert_eq!(msg.agent_id.as_deref(), Some("def456"));
        assert_eq!(msg.agent_type.as_deref(), Some("Explore"));

        let msg = round_trip(STOP);
        let HookEvent::Stop { background_tasks, session_crons, last_message } = msg.event else {
            panic!("wrong event")
        };
        assert_eq!(session_crons.unwrap()[0].schedule.as_deref(), Some("0 9 * * 1-5"));
        assert!(last_message.unwrap().starts_with("I've completed"));
        let tasks = background_tasks.unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].kind.as_deref(), Some("shell"));
        assert_eq!(tasks[0].status.as_deref(), Some("running"));
    }

    #[test]
    fn other_events() {
        let cases = [
            (
                r#"{"session_id":"abc123","hook_event_name":"SessionStart","source":"resume","model":"claude-opus-5","context_tokens":182340}"#,
                HookEvent::SessionStart {
                    source: Some("resume".into()),
                    model: Some("claude-opus-5".into()),
                    session_title: None,
                },
            ),
            (
                r#"{"session_id":"abc123","hook_event_name":"UserPromptSubmit","prompt":"Write a function to calculate the factorial of a number"}"#,
                HookEvent::UserPromptSubmit {
                    prompt: "Write a function to calculate the factorial of a number".into(),
                },
            ),
            (
                r#"{"session_id":"abc123","hook_event_name":"Notification","message":"Claude needs your permission","notification_type":"permission_prompt"}"#,
                HookEvent::Notification {
                    notification_type: Some("permission_prompt".into()),
                    message: Some("Claude needs your permission".into()),
                    title: None,
                },
            ),
            (
                r#"{"session_id":"abc123","hook_event_name":"StopFailure","error":"rate_limit","error_details":"429 Too Many Requests"}"#,
                HookEvent::StopFailure {
                    error: Some("rate_limit".into()),
                    details: Some("429 Too Many Requests".into()),
                    message: None,
                },
            ),
            (
                r#"{"session_id":"abc123","hook_event_name":"Interrupt","source":"user","reason":"stop","via":"terminal"}"#,
                HookEvent::Interrupt {
                    source: Some("user".into()),
                    reason: Some("stop".into()),
                    via: Some("terminal".into()),
                },
            ),
            (
                r#"{"session_id":"abc123","hook_event_name":"PreCompact","trigger":"manual","custom_instructions":null}"#,
                HookEvent::PreCompact {
                    trigger: Some("manual".into()),
                },
            ),
            (
                r#"{"session_id":"abc123","hook_event_name":"SessionEnd","reason":"other"}"#,
                HookEvent::SessionEnd {
                    reason: Some("other".into()),
                },
            ),
            (
                r#"{"session_id":"abc123","hook_event_name":"PostModelSwitch","from_model":"claude-sonnet-5","to_model":"claude-opus-5","requested_model":"opus","source":"command"}"#,
                HookEvent::PostModelSwitch {
                    from_model: Some("claude-sonnet-5".into()),
                    to_model: Some("claude-opus-5".into()),
                },
            ),
            (
                r#"{"session_id":"abc123","hook_event_name":"TeammateIdle","teammate_name":"x"}"#,
                HookEvent::Other {
                    name: "TeammateIdle".into(),
                },
            ),
        ];
        for (json, want) in cases {
            assert_eq!(round_trip(json).event, want, "{json}");
        }
    }

    #[test]
    fn post_tool_use_agent_response() {
        let json = r#"{"session_id":"s","hook_event_name":"PostToolUse","tool_name":"Agent",
            "tool_input":{"description":"Find API endpoints","subagent_type":"Explore"},
            "tool_response":{"status":"async_launched","agentId":"a4d2c8f1e0b3a297"},
            "tool_use_id":"toolu_9"}"#;
        let HookEvent::PostToolUse { call, response } = round_trip(json).event else {
            panic!("wrong event")
        };
        assert!(call.is_agent());
        let response = response.unwrap();
        assert_eq!(response.status.as_deref(), Some("async_launched"));
        assert_eq!(response.agent_id.as_deref(), Some("a4d2c8f1e0b3a297"));
    }

    #[test]
    fn status_line_alone_and_embedded() {
        let msg = round_trip(STATUS_LINE);
        assert_eq!(msg.event, HookEvent::StatusLine);
        let sl = msg.statusline.unwrap();
        assert_eq!(sl.model.unwrap().display_name.as_deref(), Some("Opus"));
        assert_eq!(sl.cost.unwrap().total_cost_usd, Some(0.01234));
        assert_eq!(sl.context_window.unwrap().used_percentage, Some(8.0));

        let json = r#"{"hook_event_name":"Stop","session_id":"abc123",
            "statusline":{"model":{"id":"claude-opus-5-5","display_name":"Opus"},
              "cost":{"total_cost_usd":0.42},"context_window":{"used_percentage":null}},
            "usage":{"model":"claude-opus-5-5","input_tokens":2,"output_tokens":5,
              "cache_creation_input_tokens":100,"cache_read_input_tokens":1000},
            "wsl_distro":"Ubuntu"}"#;
        let msg = round_trip(json);
        let sl = msg.statusline.unwrap();
        assert_eq!(sl.cost.unwrap().total_cost_usd, Some(0.42));
        assert_eq!(sl.context_window.unwrap().used_percentage, None);
        assert_eq!(msg.usage.unwrap().context_tokens(), 1102);
        assert_eq!(msg.wsl_distro.as_deref(), Some("Ubuntu"));
    }

    #[test]
    fn effort_limits_and_cache() {
        let json = r#"{"hook_event_name":"Stop","session_id":"a","effort":{"level":"high"},"hook_version":2,
            "statusline":{"model":{"id":"claude-opus-5-6"},"effort":{"level":"medium"},"fast_mode":true,
              "rate_limits":{"five_hour":{"used_percentage":23.5,"resets_at":1800000000},"seven_day":{"used_percentage":41}},
              "prompt_cache":{"expires_at":1800000300,"recache_tokens_if_cold":193000},"saved_at":1799990000}}"#;
        let msg = round_trip(json);
        assert_eq!(msg.hook_version, 2);
        assert_eq!(msg.effort.as_deref(), Some("high"));
        let sl = msg.statusline.unwrap();
        assert_eq!(sl.effort.unwrap().level.as_deref(), Some("medium"));
        assert_eq!(sl.fast_mode, Some(true));
        let limits = sl.rate_limits.unwrap();
        assert_eq!(limits.five_hour.unwrap().resets_at, Some(1_800_000_000.0));
        assert_eq!(limits.seven_day.unwrap(), RateWindow { used_percentage: Some(41.0), resets_at: None });
        assert_eq!(sl.prompt_cache.unwrap().recache_tokens_if_cold, Some(193_000));
        assert_eq!(sl.saved_at, Some(1_799_990_000));

        // Hooks from before versions were sent, and a new field of an unknown shape.
        let json = r#"{"hook_event_name":"Stop","statusline":{"model":{"id":"claude-opus-5-6"},"fast_mode":"auto","rate_limits":[1]}}"#;
        let msg = round_trip(json);
        assert_eq!(msg.hook_version, 1);
        let sl = msg.statusline.unwrap();
        assert_eq!((sl.model.unwrap().id.as_deref(), sl.fast_mode, sl.rate_limits), (Some("claude-opus-5-6"), None, None));
    }

    #[test]
    fn questions_in_full_and_trimmed() {
        let json = r#"{"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion","tool_use_id":"q","tool_input":{"questions":[
            {"question":"Which database?","header":"Database","multiSelect":false,"options":[
              {"label":"Postgres","description":"What the API uses"},{"label":"SQLite","description":"One file"}]},
            {"question":"Which regions?","multiSelect":true}]}}"#;
        let HookEvent::PreToolUse(call) = round_trip(json).event else { panic!("wrong event") };
        let q = call.questions();
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].header.as_deref(), Some("Database"));
        assert_eq!(q[0].options.iter().map(|o| o.label.as_str()).collect::<Vec<_>>(), ["Postgres", "SQLite"]);
        assert!(q[1].multi_select && q[1].options.is_empty());
        assert!(ToolCall::default().questions().is_empty());
    }

    #[test]
    fn lenient() {
        // Wrong types are skipped, not fatal.
        let json = r#"{"hook_event_name":"Notification","session_id":7,"message":{"x":1},
            "statusline":"oops","usage":[1,2]}"#;
        let msg = parse_json(json).unwrap();
        assert_eq!(msg.session_id, None);
        assert_eq!(msg.statusline, None);
        assert_eq!(msg.usage, None);
        assert!(matches!(
            msg.event,
            HookEvent::Notification { message: None, .. }
        ));

        // Unpadded and line-wrapped base64 still decode.
        let payload = encode_payload(br#"{"hook_event_name":"Stop"}"#);
        let mut mangled = payload.trim_end_matches('=').to_owned();
        mangled.insert(20, '\n');
        assert!(matches!(
            decode_payload(mangled.as_bytes()).unwrap().event,
            HookEvent::Stop { .. }
        ));
    }

    #[test]
    fn errors() {
        assert!(!is_ours(b"9;4;1;50"));
        assert!(is_ours(b"1337;nterm-claude;e30="));
        assert!(matches!(
            decode_payload(b"777;notify;a;b"),
            Err(DecodeError::NotOurs)
        ));
        assert!(matches!(
            decode_payload(b"nterm-claude;!!!"),
            Err(DecodeError::Base64(_))
        ));
        let not_json = encode_payload(b"not json");
        assert!(matches!(
            decode_payload(not_json.as_bytes()),
            Err(DecodeError::Json(_))
        ));
        let array = encode_payload(b"[1]");
        assert!(matches!(
            decode_payload(array.as_bytes()),
            Err(DecodeError::NotAnObject)
        ));
    }
}
