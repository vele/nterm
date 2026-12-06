//! Token usage from Claude Code transcripts.
//!
//! A transcript is JSONL; each assistant line carries the API response's
//! `message.model` and `message.usage`. The status line JSON already has
//! model, cost and context use, so this is the fallback when nterm's status
//! line isn't installed: the hook script sends the last usage it finds, and
//! the UI can also read a transcript itself (see
//! [`crate::install::wsl_unc_path`] for transcripts inside WSL).

use serde::Deserialize;
use serde_json::Value;

/// Token usage of one API response in the main conversation.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct TranscriptUsage {
    /// The model that answered, such as `claude-opus-5-5`.
    pub model: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
}

impl TranscriptUsage {
    /// Tokens in the context window after this response's prompt: input plus
    /// cache writes plus cache reads (the status line's `total_input_tokens`).
    pub fn context_tokens(&self) -> u64 {
        self.input_tokens + self.cache_creation_input_tokens + self.cache_read_input_tokens
    }
}

/// Usage from one transcript line, if it is a main-conversation assistant
/// message with usage. Subagent (`isSidechain`) lines are skipped.
pub fn parse_line(line: &str) -> Option<TranscriptUsage> {
    let line = line.trim();
    if !line.contains("\"usage\"") {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let message = value.get("message")?;
    let usage = message.get("usage")?;
    let mut parsed = TranscriptUsage::deserialize(usage).ok()?;
    parsed.model = message
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(parsed)
}

/// The last usage in a chunk of transcript text, such as its tail. A partial
/// first or last line is ignored.
pub fn last_usage(text: &str) -> Option<TranscriptUsage> {
    text.lines().rev().find_map(parse_line)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = r#"{"parentUuid":"p","isSidechain":false,"type":"assistant","message":{"model":"claude-opus-5-5","id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"hi"}],"usage":{"input_tokens":2,"cache_creation_input_tokens":947,"cache_read_input_tokens":303056,"output_tokens":1241,"service_tier":"standard","cache_creation":{"ephemeral_1h_input_tokens":947}}},"timestamp":"2026-12-06T10:00:00Z"}"#;

    #[test]
    fn parses_assistant_usage() {
        let usage = parse_line(LINE).unwrap();
        assert_eq!(usage.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(usage.output_tokens, 1241);
        assert_eq!(usage.context_tokens(), 2 + 947 + 303056);
    }

    #[test]
    fn skips_sidechain_and_other_lines() {
        let side = LINE.replace(r#""isSidechain":false"#, r#""isSidechain":true"#);
        assert_eq!(parse_line(&side), None);
        assert_eq!(
            parse_line(r#"{"type":"user","message":{"content":"x"}}"#),
            None
        );
        assert_eq!(parse_line("{\"usage\": trunc"), None);

        let text = format!("{LINE}\n{side}\n{{\"type\":\"user\"}}\n{{\"partial");
        assert_eq!(last_usage(&text).unwrap().output_tokens, 1241);
    }
}
