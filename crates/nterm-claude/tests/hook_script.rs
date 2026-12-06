//! Runs the real hook script with `sh` and decodes what it prints.
#![cfg(unix)]

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use nterm_claude::install::HOOK_SCRIPT;
use nterm_claude::protocol::{HookEvent, decode_payload};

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
    use nterm_claude::install::STATUSLINE_SCRIPT;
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
