//! Claude Code integration for nterm: shows what a `claude` session in a pane
//! is doing (working, waiting for input, idle), its model, current tool,
//! cost, context use and running subagents.
//!
//! Data path: Claude Code runs nterm's hook script for each hook event; the
//! script answers with a `terminalSequence` that Claude Code writes to its
//! terminal, `ESC ] 777 ; nterm-claude ; <base64 JSON> BEL`. nterm's OSC
//! scanner hands the payload to [`protocol::decode_payload`], and the pane's
//! [`state::ClaudeSession`] is updated with [`state::ClaudeSession::apply`].
//!
//! - [`protocol`]: the OSC payload and the typed hook events.
//! - [`state`]: the session model and its status bar summary.
//! - [`transcript`]: token usage from transcript lines.
//! - [`answer`]: the files that carry a question's answer the other way.
//! - [`install`]: adds and removes the hooks in a Claude Code settings dir.

pub mod answer;
pub mod hook;
pub mod install;
pub mod protocol;
pub mod state;
pub mod transcript;

pub use install::{InstallReport, UninstallReport, install_hooks, uninstall_hooks};
pub use protocol::{HookEvent, HookMessage, MAX_OSC_LEN, decode_payload, is_ours};
pub use state::{ClaudeSession, Status, Subagent, ToolActivity};
