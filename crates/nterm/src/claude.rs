//! Claude Code awareness: session state per pane from hook events, the views that show
//! it, and the `--install-claude-hooks` command.

use std::time::{Duration, SystemTime};

use nterm_claude::state::DEFAULT_STALE_AFTER;
use nterm_claude::{ClaudeSession, Status, decode_payload};
use nterm_render::{AgentSessionView, ClaudeMark};

/// What changed when events were applied, so the app can get the user's attention.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Transition {
    pub finished: bool,
    pub needs_input: bool,
}

/// Apply raw OSC payloads to a pane's session. Returns notable transitions.
pub fn apply_payloads(session: &mut Option<ClaudeSession>, payloads: Vec<String>, now: SystemTime) -> Transition {
    let mut t = Transition::default();
    for payload in payloads {
        let msg = match decode_payload(payload.as_bytes()) {
            Ok(m) => m,
            Err(e) => {
                log::debug!("bad claude payload: {e}");
                continue;
            }
        };
        let before = session.as_ref().map(|s| s.status);
        match session {
            // A new session id means claude was restarted in this pane.
            Some(s) if msg.session_id.is_some() && s.session_id.is_some() && s.session_id != msg.session_id => {
                *s = ClaudeSession::from_message(&msg, now);
            }
            Some(s) => s.apply(&msg, now),
            None => *session = Some(ClaudeSession::from_message(&msg, now)),
        }
        let after = session.as_ref().map(|s| s.status);
        if before != after {
            match after {
                Some(Status::Idle) if before == Some(Status::Working) => t.finished = true,
                Some(Status::WaitingForInput) => t.needs_input = true,
                _ => {}
            }
        }
    }
    t
}

/// Forget sessions that ended or went silent (SessionEnd isn't always delivered).
pub fn expire(session: &mut Option<ClaudeSession>, now: SystemTime) {
    let gone = session.as_ref().is_some_and(|s| {
        (s.status == Status::Ended && s.quiet_for(now) > Duration::from_secs(20))
            || (s.status != Status::WaitingForInput && s.is_stale(now, DEFAULT_STALE_AFTER))
    });
    if gone {
        *session = None;
    }
}

pub fn mark(session: &ClaudeSession) -> Option<ClaudeMark> {
    match session.status {
        Status::Working => Some(ClaudeMark::Working),
        Status::WaitingForInput => Some(ClaudeMark::NeedsInput),
        Status::Idle => Some(ClaudeMark::Idle),
        Status::Ended => None,
    }
}

pub fn ago(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

/// Status bar text for a session.
pub fn status_badge(session: &ClaudeSession) -> String {
    let mut s = session.summary();
    if session.status == Status::WaitingForInput {
        s = format!("● needs input · {}", s.trim_start_matches("✳ "));
    }
    s
}

pub fn agent_view(tab: &str, session: &ClaudeSession, now: SystemTime) -> Option<AgentSessionView> {
    let mark = mark(session)?;
    let headline = match session.status {
        Status::WaitingForInput => session.attention.clone().unwrap_or_else(|| "needs your input".into()),
        _ => {
            let a = session.activity();
            if a.is_empty() { session.status.label().to_string() } else { a }
        }
    };
    let mut detail = Vec::new();
    if let Some(m) = session.model_name() {
        detail.push(m);
    }
    if let Some(c) = session.total_cost_usd {
        detail.push(format!("${c:.2}"));
    }
    if let Some(p) = session.context_percent {
        detail.push(format!("{p:.0}% context"));
    }
    detail.push(format!("{} for {}", session.status.label(), ago(now.duration_since(session.status_since).unwrap_or_default())));
    if let Some(prompt) = &session.last_prompt {
        detail.push(format!("“{prompt}”"));
    }

    // Running subagents first, then the most recent finished ones.
    let mut subagents: Vec<(String, bool, String)> = session
        .subagents
        .iter()
        .filter(|a| !a.finished)
        .map(|a| {
            let label = match &a.activity {
                Some(act) => format!("{} — {act}", a.label()),
                None => a.label().to_string(),
            };
            (label, true, ago(now.duration_since(a.started_at).unwrap_or_default()))
        })
        .collect();
    let finished: Vec<_> = session.subagents.iter().filter(|a| a.finished).rev().take(3).collect();
    for a in finished {
        let took = a.finished_at.and_then(|f| f.duration_since(a.started_at).ok()).unwrap_or_default();
        subagents.push((a.label().to_string(), false, format!("done in {}", ago(took))));
    }
    subagents.truncate(8);

    Some(AgentSessionView { tab: tab.to_string(), mark, headline, detail: detail.join(" · "), subagents })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookMode {
    Event,
    StatusLine,
}

/// Whether this process is Claude Code's hook: started as `nterm-hook.exe` (the copy
/// the installer makes) or with `--claude-hook` / `--claude-statusline`.
pub fn hook_mode() -> Option<HookMode> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--claude-statusline") => Some(HookMode::StatusLine),
        Some("--claude-hook") => Some(HookMode::Event),
        _ if is_hook_exe() && args.iter().any(|a| a == "--statusline") => Some(HookMode::StatusLine),
        _ if is_hook_exe() => Some(HookMode::Event),
        _ => None,
    }
}

fn is_hook_exe() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().eq_ignore_ascii_case("nterm-hook")))
        .unwrap_or(false)
}

/// Read the hook input from stdin and print the answer. Never fails loudly:
/// a hook that errors would show up in Claude Code.
pub fn run_hook(mode: HookMode) {
    use std::io::{Read, Write};
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return;
    }
    // Snapshots live next to the hook executable, or in <claude config>/nterm.
    let here = if is_hook_exe() {
        std::env::current_exe().ok().and_then(|p| p.parent().map(std::path::Path::to_path_buf))
    } else {
        std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(|h| std::path::PathBuf::from(h).join(".claude")))
            .map(|d| d.join("nterm"))
    };
    let Some(here) = here else { return };
    let out = match mode {
        HookMode::StatusLine => Some(nterm_claude::hook::statusline_output(&input, &here)),
        HookMode::Event => {
            if !nterm_claude::hook::enabled(|k| std::env::var(k).ok()) {
                return;
            }
            let distro = std::env::var("WSL_DISTRO_NAME").ok();
            nterm_claude::hook::event_output(&input, &here, distro.as_deref())
        }
    };
    if let Some(out) = out {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{out}");
        let _ = stdout.flush();
    }
}

/// `nterm --install-claude-hooks` / `--uninstall-claude-hooks`: returns the report text.
pub fn run_installer(uninstall: bool, distros: &[String]) -> String {
    let names: Vec<&str> = distros.iter().map(String::as_str).collect();
    let dirs = nterm_claude::install::candidate_claude_dirs(&names);
    let mut out = String::new();
    let mut any = false;
    for dir in dirs.iter().filter(|d| d.exists) {
        any = true;
        let place = match &dir.location {
            nterm_claude::install::ClaudeDirLocation::Local => if cfg!(windows) { "Windows" } else { "This computer" }.to_string(),
            nterm_claude::install::ClaudeDirLocation::Wsl { distro, user } => format!("WSL {distro} ({user})"),
        };
        if uninstall {
            match nterm_claude::uninstall_hooks(&dir.path) {
                Ok(r) => out.push_str(&format!(
                    "{place}: removed {} hook(s){}\n  {}\n",
                    r.removed.len(),
                    if r.statusline_removed { " and the status line" } else { "" },
                    r.settings_path.display()
                )),
                Err(e) => out.push_str(&format!("{place}: failed: {e:#}\n")),
            }
            continue;
        }
        // Claude Code on Windows may have no `sh`: use nterm itself as the hook there.
        let native_hook = match dir.location {
            nterm_claude::install::ClaudeDirLocation::Local if cfg!(windows) => std::env::current_exe().ok(),
            _ => None,
        };
        let options = nterm_claude::install::InstallOptions { native_hook, ..Default::default() };
        match nterm_claude::install::install_hooks_with(&dir.path, &options) {
            Ok(r) => {
                out.push_str(&format!("{place}: {}\n", r.settings_path.display()));
                if !r.added.is_empty() {
                    out.push_str(&format!("  added hooks: {}\n", r.added.join(", ")));
                }
                if !r.updated.is_empty() {
                    out.push_str(&format!("  updated hooks: {}\n", r.updated.join(", ")));
                }
                if r.added.is_empty() && r.updated.is_empty() {
                    out.push_str("  already up to date\n");
                }
                if let Some(b) = &r.backup_path {
                    out.push_str(&format!("  backup: {}\n", b.display()));
                }
                let sl = match &r.statusline {
                    nterm_claude::install::StatusLineOutcome::Installed => "status line: installed nterm's".to_string(),
                    nterm_claude::install::StatusLineOutcome::Ours => "status line: nterm's (current)".to_string(),
                    nterm_claude::install::StatusLineOutcome::Chained(cmd) => {
                        format!("status line: yours ({cmd}) still shows; nterm reads cost/context first")
                    }
                    nterm_claude::install::StatusLineOutcome::UserOwned(_) => {
                        "status line: yours, left alone (cost/context % won't show in nterm)".to_string()
                    }
                    nterm_claude::install::StatusLineOutcome::NotSet => "status line: not set".to_string(),
                };
                out.push_str(&format!("  {sl}\n"));
            }
            Err(e) => out.push_str(&format!("{place}: failed: {e:#}\n")),
        }
    }
    if !any {
        let looked = if cfg!(windows) { "%USERPROFILE%\\.claude and ~/.claude in each WSL distro" } else { "~/.claude, or $CLAUDE_CONFIG_DIR" };
        out.push_str(&format!("No Claude Code config found (looked for {looked}). Run claude once first.\n"));
    }
    out
}

/// A git worktree / branch name for an agent's task: its first few words, lowercased
/// and dashed ("Fix the login redirect bug" -> "fix-the-login-redirect").
pub fn worktree_name(task: &str) -> String {
    let words: Vec<String> = task
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let mut name = String::new();
    for w in words {
        if !name.is_empty() && name.len() + 1 + w.len() > 28 {
            break;
        }
        if !name.is_empty() {
            name.push('-');
        }
        name.push_str(&w[..w.len().min(28)]);
    }
    if name.is_empty() { "agent".into() } else { name }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nterm_claude::protocol::encode_payload;

    fn payload(json: &str) -> String {
        encode_payload(json.as_bytes())
    }

    #[test]
    fn session_lifecycle_and_transitions() {
        let now = SystemTime::now();
        let mut s = None;
        let t = apply_payloads(
            &mut s,
            vec![
                payload(r#"{"hook_event_name":"SessionStart","session_id":"a","cwd":"/src"}"#),
                payload(r#"{"hook_event_name":"UserPromptSubmit","session_id":"a","prompt":"fix the bug"}"#),
            ],
            now,
        );
        assert_eq!(t, Transition::default());
        assert_eq!(s.as_ref().map(|s| s.status), Some(Status::Working));

        let t = apply_payloads(&mut s, vec![payload(r#"{"hook_event_name":"Stop","session_id":"a"}"#)], now);
        assert!(t.finished);
        assert_eq!(mark(s.as_ref().unwrap()), Some(ClaudeMark::Idle));

        // A different session id replaces the old session.
        apply_payloads(&mut s, vec![payload(r#"{"hook_event_name":"SessionStart","session_id":"b"}"#)], now);
        assert_eq!(s.as_ref().unwrap().session_id.as_deref(), Some("b"));
    }

    /// Events captured from a real interactive Claude Code session (hooks installed,
    /// paths scrubbed), sent the way Claude Code writes them and read back through
    /// the same OSC scanner the PTY reader uses.
    #[test]
    fn replays_a_real_session_through_the_scanner() {
        let fixture = include_str!("../tests/fixtures/claude-interactive-session.jsonl");
        let mut bytes = b"prompt$ ".to_vec();
        for line in fixture.lines() {
            bytes.extend(nterm_claude::protocol::encode_osc(line.as_bytes()));
            bytes.extend(b"\x1b[2Ksome tui output\r\n");
        }
        let mut scanner = nterm_term::osc::OscScanner::default();
        let mut signals = nterm_term::Signals::default();
        // Split at an awkward place, as PTY reads do.
        let (a, b) = bytes.split_at(bytes.len() / 2 + 7);
        scanner.feed(a, &mut signals, &mut Vec::new());
        scanner.feed(b, &mut signals, &mut Vec::new());
        assert_eq!(signals.claude.len(), 3);

        let mut session = None;
        let t = apply_payloads(&mut session, std::mem::take(&mut signals.claude), SystemTime::now());
        assert!(t.finished, "Stop after a prompt is a finished turn");
        let s = session.unwrap();
        assert_eq!(s.status, Status::Idle);
        assert_eq!(s.model_name().as_deref(), Some("Haiku 5.5"));
        assert!(s.total_cost_usd.is_some_and(|c| c > 0.0));
        assert_eq!(s.wsl_distro.as_deref(), Some("Ubuntu"));
        assert_eq!(mark(&s), Some(ClaudeMark::Idle));
    }

    #[test]
    fn ignores_garbage() {
        let mut s = None;
        apply_payloads(&mut s, vec!["nterm-claude;!!!".into()], SystemTime::now());
        assert!(s.is_none());
    }

    #[test]
    fn worktree_names() {
        assert_eq!(super::worktree_name("Fix the login redirect bug, please"), "fix-the-login-redirect-bug");
        assert_eq!(super::worktree_name("  Add `--json` to nterm --version!"), "add-json-to-nterm-version");
        assert_eq!(super::worktree_name("ünïcode only ✨"), "n-code-only");
        assert_eq!(super::worktree_name("???"), "agent");
    }
}
