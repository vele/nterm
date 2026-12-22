//! The hook and status line as native code, for Claude Code on Windows, where
//! there may be no `sh` or `jq` (hooks run in Git Bash or, without it,
//! PowerShell). nterm copies itself to `.claude/nterm/nterm-hook.exe`, and that
//! copy runs this instead of opening a window. It produces the same messages
//! and snapshots as `scripts/nterm-hook.sh` and `scripts/nterm-statusline.sh`:
//! change them together (tests/hook_script.rs compares the two). It doesn't wait for
//! answers from nterm as `scripts/nterm-answer.sh` does.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde_json::{Map, Value, json};

use crate::install::HOOK_VERSION;
use crate::protocol::encode_payload;

/// Claude Code accepts at most 4096 bytes of `terminalSequence`; stay below.
const MAX_B64: usize = 4000;
/// The same limit before base64.
const MAX_JSON: usize = MAX_B64 / 4 * 3;

/// Whether to forward events in this environment: inside nterm, or when nothing
/// says it's another terminal. `NTERM_CLAUDE=0/1` forces it.
pub fn enabled(env: impl Fn(&str) -> Option<String>) -> bool {
    match env("NTERM_CLAUDE").as_deref() {
        Some("0" | "off" | "false" | "no") => return false,
        Some("1" | "on" | "true" | "yes") => return true,
        _ => {}
    }
    let term = env("TERM_PROGRAM").unwrap_or_default();
    if term == "nterm" {
        return true;
    }
    if env("WT_SESSION").is_some_and(|s| !s.is_empty()) {
        return false;
    }
    matches!(term.as_str(), "" | "tmux" | "screen")
}

fn cut(v: Option<&Value>, n: usize) -> Value {
    match v {
        Some(Value::String(s)) if s.chars().count() > n => Value::String(s.chars().take(n).collect::<String>() + "…"),
        Some(v @ Value::String(_)) => v.clone(),
        Some(v) if !v.is_null() => v.clone(),
        _ => Value::Null,
    }
}

fn string(v: Option<&Value>) -> Value {
    match v {
        Some(v @ Value::String(_)) => v.clone(),
        _ => Value::Null,
    }
}

fn clean(map: Map<String, Value>) -> Map<String, Value> {
    map.into_iter().filter(|(_, v)| !v.is_null()).collect()
}

/// An object of these fields, without the null ones.
fn object<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::Object(clean(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect()))
}

fn field(v: &Value, key: &str) -> Value {
    v.get(key).cloned().unwrap_or(Value::Null)
}

/// The objects among the first `n` entries of an array, each changed by `f`.
fn objects(v: Option<&Value>, n: usize, f: impl Fn(&Value) -> Value) -> Value {
    match v {
        Some(Value::Array(list)) => Value::Array(list.iter().take(n).filter(|v| v.is_object()).map(f).collect()),
        _ => Value::Null,
    }
}

/// `AskUserQuestion`'s questions with their options' labels.
fn questions(v: Option<&Value>) -> Value {
    objects(v, 4, |q| {
        object([
            ("question", cut(q.get("question"), 200)),
            ("header", cut(q.get("header"), 20)),
            ("multiSelect", if q["multiSelect"] == json!(true) { json!(true) } else { Value::Null }),
            ("options", objects(q.get("options"), 4, |o| object([("label", cut(o.get("label"), 60))]))),
        ])
    })
}

/// The work in flight: what can wake Claude up comes first, and the first
/// eight in full.
fn background_tasks(v: Option<&Value>) -> Value {
    let Value::Array(mut tasks) = objects(v, 200, Value::clone) else { return Value::Null };
    tasks.sort_by_key(|t| !matches!(t["type"].as_str(), Some("workflow" | "subagent")));
    let short = |(i, t): (usize, &Value)| {
        if i >= 8 {
            return object([("id", field(t, "id")), ("type", field(t, "type"))]);
        }
        object([
            ("id", field(t, "id")),
            ("type", field(t, "type")),
            ("status", field(t, "status")),
            ("name", cut(t.get("name"), 60)),
            ("description", cut(t.get("description"), 80)),
            ("agent_type", field(t, "agent_type")),
        ])
    };
    Value::Array(tasks.iter().take(24).enumerate().map(short).collect())
}

/// Gives up the least useful parts of a message until it fits, in the end all
/// but the fields that drive the state.
fn shrink(m: &mut Map<String, Value>) -> bool {
    let fits = |m: &Map<String, Value>| serde_json::to_string(m).is_ok_and(|s| s.len() <= MAX_JSON);
    for step in 0..7 {
        if fits(m) {
            return true;
        }
        let questions = m.get_mut("tool_input").and_then(|t| t.get_mut("questions")).and_then(Value::as_array_mut);
        match step {
            0 => without(questions, "options"),
            1..=3 => {
                if let Some(q) = questions {
                    q.truncate(4 - step);
                }
            }
            4 => without(m.get_mut("background_tasks").and_then(Value::as_array_mut), "description"),
            5 => m.retain(|k, _| !matches!(k.as_str(), "last_assistant_message" | "error_details")),
            _ => m.retain(|k, _| {
                matches!(
                    k.as_str(),
                    "hook_version" | "hook_event_name" | "session_id" | "agent_id" | "agent_type" | "tool_name" | "tool_use_id"
                        | "notification_type" | "source" | "reason" | "via" | "trigger" | "to_model" | "effort" | "wsl_distro"
                )
            }),
        }
    }
    fits(m)
}

fn without(list: Option<&mut Vec<Value>>, key: &str) {
    for o in list.into_iter().flatten().filter_map(Value::as_object_mut) {
        o.remove(key);
    }
}

fn session_id(o: &Map<String, Value>) -> Option<&str> {
    o.get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)))
}

/// The JSON a hook prints for one event, or `None` to print nothing.
/// `here` is the directory holding the status line snapshots.
pub fn event_output(input: &str, here: &Path, wsl_distro: Option<&str>) -> Option<String> {
    let v: Value = serde_json::from_str(input).ok()?;
    let o = v.as_object()?;
    let event = o.get("hook_event_name")?.as_str()?;
    let status_dir = here.join("status");
    if event == "SessionStart" {
        prune(&status_dir, Duration::from_secs(2 * 24 * 3600));
    }

    let statusline = session_id(o)
        .and_then(|sid| std::fs::read_to_string(status_dir.join(format!("{sid}.json"))).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or(Value::Null);
    let usage = if statusline.is_null() && matches!(event, "Stop" | "PostToolUse" | "SessionStart") {
        o.get("transcript_path").and_then(Value::as_str).and_then(transcript_usage).unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let empty = Map::new();
    let ti = o.get("tool_input").and_then(Value::as_object).unwrap_or(&empty);
    let tr = o.get("tool_response").and_then(Value::as_object).unwrap_or(&empty);
    let mut m = Map::new();
    m.insert("hook_version".into(), json!(HOOK_VERSION));
    for k in ["hook_event_name", "session_id", "cwd", "transcript_path", "permission_mode", "agent_id", "agent_type", "source"] {
        m.insert(k.into(), o.get(k).cloned().unwrap_or(Value::Null));
    }
    m.insert("model".into(), string(o.get("model")));
    m.insert("session_title".into(), cut(o.get("session_title"), 80));
    let level = o.get("effort").and_then(|e| e.get("level")).and_then(Value::as_str);
    m.insert("effort".into(), level.map_or(Value::Null, |l| json!({ "level": l })));
    m.insert("prompt".into(), cut(o.get("prompt"), 160));
    m.insert("tool_name".into(), o.get("tool_name").cloned().unwrap_or(Value::Null));
    m.insert("tool_use_id".into(), o.get("tool_use_id").cloned().unwrap_or(Value::Null));
    if o.get("tool_input").is_some_and(|v| !v.is_null()) {
        let mut t = Map::new();
        t.insert("command".into(), cut(ti.get("command"), 160));
        t.insert("description".into(), cut(ti.get("description"), 100));
        for k in ["file_path", "notebook_path", "path", "subagent_type", "skill", "model"] {
            t.insert(k.into(), string(ti.get(k)));
        }
        t.insert("pattern".into(), cut(ti.get("pattern"), 100));
        t.insert("url".into(), cut(ti.get("url"), 160));
        t.insert("query".into(), cut(ti.get("query"), 100));
        t.insert("run_in_background".into(), ti.get("run_in_background").cloned().unwrap_or(Value::Null));
        t.insert("questions".into(), questions(ti.get("questions")));
        m.insert("tool_input".into(), Value::Object(clean(t)));
    }
    let resp = clean(Map::from_iter([
        ("status".to_string(), string(tr.get("status"))),
        ("agentId".to_string(), string(tr.get("agentId"))),
    ]));
    if !resp.is_empty() {
        m.insert("tool_response".into(), Value::Object(resp));
    }
    m.insert("error".into(), cut(o.get("error"), 160));
    m.insert("error_details".into(), cut(o.get("error_details"), 200));
    if o.get("agent_id").is_none_or(Value::is_null) {
        m.insert("last_assistant_message".into(), cut(o.get("last_assistant_message"), 200));
    }
    m.insert("message".into(), cut(o.get("message"), 160));
    m.insert("title".into(), cut(o.get("title"), 80));
    m.insert("reason".into(), string(o.get("reason")));
    for k in ["is_interrupt", "notification_type", "via", "trigger", "from_model", "to_model", "new_cwd"] {
        m.insert(k.into(), o.get(k).cloned().unwrap_or(Value::Null));
    }
    m.insert("background_tasks".into(), background_tasks(o.get("background_tasks")));
    let cron = |c: &Value| object([("id", field(c, "id")), ("schedule", field(c, "schedule")), ("recurring", field(c, "recurring"))]);
    m.insert("session_crons".into(), objects(o.get("session_crons"), 8, cron));
    m.insert("statusline".into(), statusline);
    m.insert("usage".into(), usage);
    m.insert("wsl_distro".into(), wsl_distro.filter(|d| !d.is_empty()).map_or(Value::Null, |d| json!(d)));
    let mut m = clean(m);
    if !shrink(&mut m) {
        return None;
    }
    let b64 = encode_payload(Value::Object(m).to_string().as_bytes());
    Some(json!({ "terminalSequence": format!("\x1b]777;{b64}\x07") }).to_string())
}

/// The last token usage in the transcript's tail, as the hook forwards it.
fn transcript_usage(path: &str) -> Option<Value> {
    let path = match path.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(|h| Path::new(&h).join(rest))?,
        None => Path::new(path).to_path_buf(),
    };
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(256 * 1024))).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let u = crate::transcript::last_usage(&String::from_utf8_lossy(&buf))?;
    Some(json!({
        "model": u.model,
        "input_tokens": u.input_tokens,
        "output_tokens": u.output_tokens,
        "cache_creation_input_tokens": u.cache_creation_input_tokens,
        "cache_read_input_tokens": u.cache_read_input_tokens,
    }))
}

fn prune(dir: &Path, older_than: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    for e in entries.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| now.duration_since(t).unwrap_or_default() > older_than);
        if old && e.path().extension().is_some_and(|x| x == "json") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// What the hook forwards of the status line JSON.
fn snapshot(v: &Value) -> Value {
    let at = |path: &str| v.pointer(path).cloned().unwrap_or(Value::Null);
    // Leaves out parts with nothing in them, too.
    let part = |v: Value| if v.as_object().is_some_and(Map::is_empty) { Value::Null } else { v };
    let window = |key: &str| {
        part(object([
            ("used_percentage", at(&format!("/rate_limits/{key}/used_percentage"))),
            ("resets_at", at(&format!("/rate_limits/{key}/resets_at"))),
        ]))
    };
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs();
    object([
        ("model", part(object([("id", at("/model/id")), ("display_name", at("/model/display_name"))]))),
        ("cost", part(object([("total_cost_usd", at("/cost/total_cost_usd"))]))),
        (
            "context_window",
            part(object([
                ("used_percentage", at("/context_window/used_percentage")),
                ("context_window_size", at("/context_window/context_window_size")),
                ("total_input_tokens", at("/context_window/total_input_tokens")),
            ])),
        ),
        ("session_name", at("/session_name")),
        ("effort", part(object([("level", at("/effort/level"))]))),
        ("fast_mode", at("/fast_mode")),
        ("rate_limits", part(object([("five_hour", window("five_hour")), ("seven_day", window("seven_day"))]))),
        (
            "prompt_cache",
            part(object([
                ("expires_at", at("/prompt_cache/expires_at")),
                ("recache_tokens_if_cold", at("/prompt_cache/recache_tokens_if_cold")),
            ])),
        ),
        ("saved_at", json!(now)),
    ])
}

/// The status line: saves the snapshot the hook forwards, and returns the line
/// to show (model · folder · context · cost).
pub fn statusline_output(input: &str, here: &Path) -> String {
    let Ok(v) = serde_json::from_str::<Value>(input) else { return "Claude".into() };
    if let Some(sid) = v.as_object().and_then(session_id) {
        let snap = snapshot(&v);
        let dir = here.join("status");
        if std::fs::create_dir_all(&dir).is_ok() {
            let tmp = dir.join(format!(".{sid}.{}", std::process::id()));
            if std::fs::write(&tmp, format!("{snap}\n")).is_ok() {
                let _ = std::fs::rename(&tmp, dir.join(format!("{sid}.json")));
            }
            let _ = std::fs::remove_file(&tmp);
        }
    }
    let mut parts = Vec::new();
    if let Some(m) = v.pointer("/model/display_name").and_then(Value::as_str) {
        parts.push(m.to_string());
    }
    let dir = v.pointer("/workspace/current_dir").or_else(|| v.get("cwd")).and_then(Value::as_str).unwrap_or("");
    if let Some(last) = dir.rsplit(['/', '\\']).find(|s| !s.is_empty()) {
        parts.push(last.to_string());
    }
    if let Some(p) = v.pointer("/context_window/used_percentage").and_then(Value::as_f64) {
        parts.push(format!("{}% ctx", p.floor()));
    }
    if let Some(c) = v.pointer("/cost/total_cost_usd").and_then(Value::as_f64) {
        parts.push(format!("${c:.2}"));
    }
    if parts.is_empty() { "Claude".into() } else { parts.join(" · ") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{HookEvent, decode_payload};

    fn decode(out: &str) -> crate::protocol::HookMessage {
        let v: Value = serde_json::from_str(out).unwrap();
        let seq = v["terminalSequence"].as_str().unwrap();
        let body = seq.strip_prefix("\x1b]").unwrap().strip_suffix('\x07').unwrap();
        decode_payload(body.as_bytes()).unwrap()
    }

    #[test]
    fn gating() {
        let env = |pairs: &'static [(&'static str, &'static str)]| move |k: &str| pairs.iter().find(|p| p.0 == k).map(|p| p.1.to_string());
        assert!(enabled(env(&[("TERM_PROGRAM", "nterm"), ("WT_SESSION", "x")])));
        assert!(!enabled(env(&[("WT_SESSION", "x")])));
        assert!(!enabled(env(&[("TERM_PROGRAM", "vscode")])));
        assert!(enabled(env(&[])));
        assert!(!enabled(env(&[("TERM_PROGRAM", "nterm"), ("NTERM_CLAUDE", "0")])));
        assert!(enabled(env(&[("TERM_PROGRAM", "vscode"), ("NTERM_CLAUDE", "1")])));
    }

    #[test]
    fn trims_and_forwards_with_snapshot() {
        let dir = std::env::temp_dir().join(format!("nterm-hook-native-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let line = statusline_output(
            r#"{"session_id":"s1","model":{"id":"claude-opus-5-5","display_name":"Opus 5.5"},"workspace":{"current_dir":"C:\\src\\app"},"cost":{"total_cost_usd":0.5},"context_window":{"used_percentage":12.7}}"#,
            &dir,
        );
        assert_eq!(line, "Opus 5.5 · app · 12% ctx · $0.50");

        let long = "x".repeat(10_000);
        let input = json!({
            "hook_event_name": "PreToolUse", "session_id": "s1", "cwd": "C:\\src\\app",
            "tool_name": "Bash", "tool_use_id": "t1",
            "tool_input": { "command": long, "description": "build it", "content": long },
        })
        .to_string();
        let out = event_output(&input, &dir, None).unwrap();
        let msg = decode(&out);
        assert!(matches!(msg.event, HookEvent::PreToolUse(_)));
        assert_eq!(msg.statusline.and_then(|s| s.cost).and_then(|c| c.total_cost_usd), Some(0.5));
        assert!(out.len() < 4096);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignores_junk() {
        assert!(event_output("not json", Path::new("."), None).is_none());
        assert!(event_output("{}", Path::new("."), None).is_none());
    }
}
