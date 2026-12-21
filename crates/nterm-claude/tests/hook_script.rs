//! Runs the real hook script with `sh` and decodes what it prints.
#![cfg(unix)]

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use nterm_claude::install::{HOOK_SCRIPT, HOOK_VERSION, STATUSLINE_SCRIPT};
use nterm_claude::protocol::{HookEvent, decode_payload};
use serde_json::json;

fn run_hook(input: &str, envs: &[(&str, &str)]) -> Option<String> {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nterm-claude-hook-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("nterm-hook.sh");
    std::fs::write(&script, HOOK_SCRIPT).unwrap();

    let mut cmd = Command::new("sh");
    cmd.arg(&script)
        .env_remove("WT_SESSION")
        .env("TERM_PROGRAM", "nterm")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().ok()?;
    // A gated-off hook exits without reading stdin, so the pipe may already be closed.
    match child.stdin.take().unwrap().write_all(input.as_bytes()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
        r => r.unwrap(),
    }
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    Some(String::from_utf8(out.stdout).unwrap())
}

/// Checks the output the way Claude Code does and returns the OSC payload.
fn terminal_sequence(stdout: &str) -> Vec<u8> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let seq = value["terminalSequence"].as_str().unwrap();
    assert!(
        seq.len() <= 4096,
        "Claude Code rejects sequences over 4096 bytes"
    );
    let body = seq
        .strip_prefix("\x1b]777;")
        .and_then(|s| s.strip_suffix('\x07'))
        .unwrap();
    assert!(!body.contains('\x1b') && !body.contains('\x07'));
    body.as_bytes().to_vec()
}

const PRE_EDIT: &str = r#"{"session_id":"abc123","transcript_path":"/nonexistent/t.jsonl","cwd":"/home/user/my-project","permission_mode":"default","hook_event_name":"PreToolUse","tool_name":"Write","tool_input":{"file_path":"/home/user/my-project/src/app.rs","content":"CONTENT"},"tool_use_id":"toolu_01"}"#;

#[test]
fn forwards_trimmed_events() {
    let big = PRE_EDIT.replace("CONTENT", &"x".repeat(50_000));
    for jq in ["1", "0"] {
        for input in [PRE_EDIT.to_owned(), big.clone()] {
            let Some(out) = run_hook(&input, &[("NTERM_CLAUDE_JQ", jq)]) else {
                return; // no sh
            };
            let msg = decode_payload(&terminal_sequence(&out)).unwrap();
            assert_eq!(msg.session_id.as_deref(), Some("abc123"));
            let HookEvent::PreToolUse(call) = msg.event else {
                panic!("wrong event")
            };
            assert_eq!(call.tool_name, "Write");
            assert_eq!(call.tool_use_id.as_deref(), Some("toolu_01"));
            assert_eq!(
                call.input_str("file_path"),
                Some("/home/user/my-project/src/app.rs")
            );
        }
    }
}

#[test]
fn quiet_in_other_terminals() {
    let Some(out) = run_hook(PRE_EDIT, &[("TERM_PROGRAM", "vscode")]) else {
        return;
    };
    assert_eq!(out, "");
    let out = run_hook(
        PRE_EDIT,
        &[("TERM_PROGRAM", "vscode"), ("NTERM_CLAUDE", "1")],
    )
    .unwrap();
    assert!(!out.is_empty());
    let out = run_hook(PRE_EDIT, &[("NTERM_CLAUDE", "0")]).unwrap();
    assert_eq!(out, "");
    assert_eq!(run_hook("", &[]).unwrap(), "");
}

#[test]
fn chained_status_line_shows_the_users_and_saves_a_snapshot() {
    let dir = std::env::temp_dir().join(format!("nterm-claude-chain-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("nterm-statusline.sh");
    std::fs::write(&script, STATUSLINE_SCRIPT).unwrap();
    // The user's own status line: echoes the model from its stdin.
    std::fs::write(dir.join("statusline-chain.cmd"), "jq -r '\"MINE \" + .model.display_name'\n").unwrap();

    let input = r#"{"session_id":"abc-1","model":{"id":"claude-opus-5-5","display_name":"Opus 5.5"},"cost":{"total_cost_usd":0.42},"context_window":{"used_percentage":37}}"#;
    let mut child = Command::new("sh")
        .arg(&script)
        .arg("--chain")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "MINE Opus 5.5");
    let snap = std::fs::read_to_string(dir.join("status/abc-1.json")).unwrap();
    assert!(snap.contains("0.42") && snap.contains("37"), "{snap}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The JSON inside what a hook printed.
fn sent(stdout: &str) -> serde_json::Value {
    use base64::Engine as _;
    let body = String::from_utf8(terminal_sequence(stdout)).unwrap();
    let b64 = body.strip_prefix("nterm-claude;").unwrap();
    serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(b64).unwrap()).unwrap()
}

/// Runs both hooks, the script (with jq) and the native one, on the same event
/// after the same status line, checks that they send the same, and returns it.
fn both(event: &serde_json::Value, status: Option<&serde_json::Value>) -> serde_json::Value {
    static N: AtomicUsize = AtomicUsize::new(0);
    let base = std::env::temp_dir().join(format!("nterm-claude-both-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let (sh, native) = (base.join("sh"), base.join("native"));
    std::fs::create_dir_all(&sh).unwrap();
    std::fs::write(sh.join("nterm-hook.sh"), HOOK_SCRIPT).unwrap();
    std::fs::write(sh.join("nterm-statusline.sh"), STATUSLINE_SCRIPT).unwrap();
    let run = |script: &str, input: &str| {
        let mut child = Command::new("sh")
            .arg(sh.join(script))
            .env_remove("WT_SESSION")
            .env("TERM_PROGRAM", "nterm")
            .env("WSL_DISTRO_NAME", "Ubuntu")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
    };
    if let Some(status) = status {
        let line = run("nterm-statusline.sh", &status.to_string());
        assert_eq!(line.trim(), nterm_claude::hook::statusline_output(&status.to_string(), &native));
    }
    let mut from_sh = sent(&run("nterm-hook.sh", &event.to_string()));
    let mut from_native = sent(&nterm_claude::hook::event_output(&event.to_string(), &native, Some("Ubuntu")).unwrap());
    let _ = std::fs::remove_dir_all(&base);
    // The two status lines ran at slightly different times.
    for v in [&mut from_sh, &mut from_native] {
        if let Some(sl) = v.get_mut("statusline").and_then(|s| s.as_object_mut()) {
            assert!(sl.remove("saved_at").unwrap().as_u64().unwrap() > 1_700_000_000);
        }
    }
    assert_eq!(from_sh, from_native);
    from_sh
}

fn has_jq() -> bool {
    Command::new("jq").arg("--version").output().is_ok_and(|o| o.status.success())
}

fn status_line() -> serde_json::Value {
    json!({
        "session_id": "abc123", "session_name": "Панель", "version": "2.1.354", "cwd": "/home/user/my-project",
        "model": {"id": "claude-opus-5-6", "display_name": "Opus 5.6"},
        "workspace": {"current_dir": "/home/user/my-project"},
        "cost": {"total_cost_usd": 0.42, "total_duration_ms": 45000},
        "context_window": {"used_percentage": 37, "context_window_size": 1000000, "total_input_tokens": 74800, "total_output_tokens": 5},
        "effort": {"level": "medium"}, "fast_mode": false, "thinking": {"enabled": true},
        "rate_limits": {"five_hour": {"used_percentage": 23.5, "resets_at": 1800000000}, "seven_day": {"used_percentage": 41, "resets_at": 1800300000}},
        "prompt_cache": {"warm": true, "ttl": "1h", "expires_at": 1800000300, "recache_tokens_if_cold": 74000}
    })
}

/// An event with the fields Claude Code sends every time.
fn event(name: &str, fields: serde_json::Value) -> serde_json::Value {
    let mut e = json!({
        "session_id": "abc123", "transcript_path": "/nonexistent/t.jsonl", "cwd": "/home/user/my-project",
        "scratchpad_dir": "/tmp/x", "permission_mode": "bypassPermissions", "hook_event_name": name,
    });
    e.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    e
}

#[test]
fn both_hooks_send_the_same() {
    if !has_jq() {
        return;
    }
    let status = status_line();
    let out = both(&event("PreToolUse", json!({
        "effort": {"level": "high"}, "model": "claude-opus-5-6", "tool_name": "Bash", "tool_use_id": "t1",
        "tool_input": {"command": "echo \"ж\" \\ ".repeat(40), "description": "d", "run_in_background": false, "timeout": 5},
    })), Some(&status));
    assert_eq!(out["hook_version"], HOOK_VERSION);
    assert_eq!(out["effort"], json!({"level": "high"}));
    assert_eq!(out["statusline"]["effort"], json!({"level": "medium"}));
    assert_eq!(out["statusline"]["fast_mode"], false);
    assert_eq!(out["statusline"]["rate_limits"], status["rate_limits"]);
    assert_eq!(out["statusline"]["prompt_cache"], json!({"expires_at": 1800000300, "recache_tokens_if_cold": 74000}));

    // Early in a session most of the status line isn't there yet.
    let early = json!({"session_id": "abc123", "model": {"id": "claude-haiku-5-5", "display_name": "Haiku 5.5"}, "cwd": "/x",
        "cost": {"total_cost_usd": 0}, "context_window": {"used_percentage": null, "context_window_size": 1000000}});
    let out = both(&event("SessionStart", json!({"source": "startup", "model": "claude-haiku-5-5"})), Some(&early));
    assert!(out["statusline"].get("effort").is_none() && out["statusline"].get("rate_limits").is_none());

    let out = both(&event("Interrupt", json!({"source": "user", "reason": "stop", "via": "terminal"})), None);
    assert_eq!((&out["source"], &out["reason"], &out["via"]), (&json!("user"), &json!("stop"), &json!("terminal")));

    let out = both(&event("StopFailure", json!({"error": "rate_limit", "error_details": "д".repeat(300), "last_assistant_message": "API Error"})), None);
    assert_eq!(out["error_details"].as_str().unwrap().chars().count(), 201);
    assert_eq!(out["last_assistant_message"], "API Error");

    both(&event("UserPromptSubmit", json!({"prompt": "🦀 crab ".repeat(100)})), Some(&status));
    both(&event("Notification", json!({"message": "Claude needs your permission", "notification_type": "permission_prompt"})), None);
    both(&event("PostToolUse", json!({"tool_name": "Agent", "tool_use_id": "t2", "tool_input": {"subagent_type": "Explore"},
        "tool_response": {"status": "async_launched", "agentId": "a1", "resolvedModel": "claude-haiku-5-5"}})), None);
    let out = both(&event("SubagentStop", json!({"agent_id": "a1", "agent_type": "Explore", "last_assistant_message": "Found it.",
        "background_tasks": [], "session_crons": []})), None);
    assert_eq!(out["background_tasks"], json!([]));
    assert!(out.get("last_assistant_message").is_none(), "only the main conversation's answer is shown");
}

#[test]
fn work_that_wakes_claude_comes_first() {
    if !has_jq() {
        return;
    }
    let mut tasks: Vec<_> = (0..10)
        .map(|i| json!({"id": format!("sh{i}"), "type": if i % 2 == 0 { "shell" } else { "monitor" }, "status": "running",
            "description": "🦀🐙".repeat(60), "command": "tail -f x"}))
        .collect();
    tasks.push(json!({"id": "a1", "type": "subagent", "status": "running", "description": "Review", "agent_type": "Explore"}));
    tasks.push(json!({"id": "w1", "type": "workflow", "status": "running", "description": "Check the docs", "name": "docs-check"}));
    let stop = event("Stop", json!({
        "effort": {"level": "medium"}, "stop_hook_active": false, "last_assistant_message": "🦀 Готово. ".repeat(200),
        "background_tasks": tasks,
        "session_crons": [{"id": "c1", "schedule": "0 9 * * 1-5", "recurring": true, "prompt": "check the build"}],
    }));
    let out = both(&stop, Some(&status_line()));
    let sent = out["background_tasks"].as_array().unwrap();
    assert_eq!(sent.len(), 12);
    assert_eq!(sent[0]["id"], "a1");
    assert_eq!((&sent[1]["id"], &sent[1]["name"]), (&json!("w1"), &json!("docs-check")));
    assert_eq!(sent[2]["id"], "sh0");
    assert_eq!(sent[11], json!({"id": "sh9", "type": "monitor"}), "past the eighth only what it is");
    assert_eq!(out["session_crons"], json!([{"id": "c1", "schedule": "0 9 * * 1-5", "recurring": true}]));
    // Too big in full: the tasks' descriptions went, the answer stayed.
    assert!(sent.iter().all(|t| t.get("description").is_none()));
    assert!(out["last_assistant_message"].as_str().unwrap().starts_with("🦀 Готово."));
}

#[test]
fn questions_are_cut_to_fit() {
    if !has_jq() {
        return;
    }
    let ask = |n: usize, text: &str| {
        let option = |i: usize| json!({"label": format!("{i} {}", text.repeat(20)), "description": text.repeat(100)});
        let question = |i: usize| json!({"question": format!("{i} {}", text.repeat(80)), "header": text.repeat(8), "multiSelect": i == 1,
            "options": (0..4).map(option).collect::<Vec<_>>()});
        let questions: Vec<_> = (0..n).map(question).collect();
        event("PreToolUse", json!({"tool_name": "AskUserQuestion", "tool_use_id": "q1", "tool_input": {"questions": questions}}))
    };
    let questions = |out: &serde_json::Value| out["tool_input"]["questions"].as_array().unwrap().clone();
    let status = status_line();

    let one = questions(&both(&ask(1, "Which one? "), Some(&status)));
    assert_eq!(one[0]["options"].as_array().unwrap().len(), 4);
    assert_eq!(one[0]["options"][0]["label"].as_str().unwrap().chars().count(), 61);
    assert!(one[0]["options"][0].get("description").is_none() && one[0].get("multiSelect").is_none());

    // Four in Cyrillic don't fit with their options, but do without.
    let four = questions(&both(&ask(4, "Какой из них? "), Some(&status)));
    assert!(four.iter().all(|q| q.get("options").is_none()));
    assert_eq!(four.len(), 4);
    assert_eq!(four[1]["multiSelect"], true);

    // In four-byte characters the later questions go too.
    let out = both(&ask(4, "🦀🐙🦑🐡"), Some(&status));
    let few = questions(&out);
    assert!((1..4).contains(&few.len()), "{}", few.len());
    assert!(few[0]["question"].as_str().unwrap().starts_with("0 🦀"));
    assert_eq!(out["tool_use_id"], "q1");
}

#[test]
fn an_event_too_big_for_anything_else_still_drives_the_state() {
    if !has_jq() {
        return;
    }
    let stop = event("Stop", json!({"cwd": format!("/home/{}", "д".repeat(3000)), "background_tasks": [{"id": "a", "type": "shell"}]}));
    let out = both(&stop, None);
    assert_eq!(out["hook_event_name"], "Stop");
    assert_eq!(out["session_id"], "abc123");
    assert_eq!(out["hook_version"], HOOK_VERSION);
    assert!(out.get("background_tasks").is_none() && out.get("cwd").is_none());
}

#[test]
fn without_jq_the_version_and_distro_still_go_out() {
    let big = PRE_EDIT.replace("CONTENT", &"x".repeat(50_000));
    for input in [PRE_EDIT.to_owned(), big] {
        let out = run_hook(&input, &[("NTERM_CLAUDE_JQ", "0"), ("WSL_DISTRO_NAME", "Ubuntu-24.04")]).unwrap();
        let msg = decode_payload(&terminal_sequence(&out)).unwrap();
        assert_eq!(msg.hook_version, HOOK_VERSION);
        assert_eq!(msg.wsl_distro.as_deref(), Some("Ubuntu-24.04"));
    }
}
