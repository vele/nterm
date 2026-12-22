//! Claude Code awareness: session state per pane from hook events, the views that show
//! it, and the `--install-claude-hooks` command.

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use nterm_claude::install::{ClaudeDir, ClaudeDirLocation, HOOK_VERSION};
use nterm_claude::state::DEFAULT_STALE_AFTER;
use nterm_claude::{ClaudeSession, HookEvent, Status, decode_payload};
use nterm_render::{AgentSessionView, ClaudeMark};

/// What changed when events were applied, so the app can get the user's attention.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Transition {
    /// The turn ended, and nothing it started keeps running to wake Claude up.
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
        let before = session.as_ref().map(|s| (s.status, s.in_turn(), s.session_id.clone()));
        let s = match session {
            Some(s) => {
                s.apply(&msg, now);
                s
            }
            None => session.insert(ClaudeSession::from_message(&msg, now)),
        };
        // A session that starts over, or that you stopped, didn't finish.
        let same = !matches!(msg.event, HookEvent::SessionStart { .. }) && before.as_ref().is_some_and(|b| b.2.is_none() || b.2 == s.session_id);
        if same && before.as_ref().is_some_and(|b| b.1) && !s.in_turn() && s.status == Status::Idle && !s.interrupted {
            t.finished = true;
        }
        if s.status == Status::WaitingForInput && before.is_none_or(|b| b.0 != Status::WaitingForInput) {
            t.needs_input = true;
        }
    }
    t
}

/// Whether the shell has taken over again from Claude Code, going by how the first
/// command to end since Claude was last heard ended (`Signals::ended_since_claude`).
/// Claude may be killed without a word, but its shell then says that it ended.
/// Suspended with Ctrl+Z it ended for the shell too, though it's still there, and a
/// tmux it runs in may only be detached. So only what a death looks like counts.
pub fn left_to_the_shell(ended: Option<Option<i32>>) -> bool {
    ended.flatten().is_some_and(|code| match code {
        // It crashed, or was killed on Windows. PowerShell says 1 for any failure.
        1 => true,
        // 128 + SIGHUP to SIGTERM. SIGSTOP, SIGTSTP and the like come after those.
        129..=143 => true,
        // Windows' own codes for a crash.
        code => code < 0,
    })
}

/// Forget sessions that ended, and mark those that went silent. A silent one may
/// be in the middle of a long build: it keeps its place, and its id to resume.
pub fn expire(session: &mut Option<ClaudeSession>, now: SystemTime) {
    let Some(s) = session else { return };
    if s.status != Status::Ended {
        s.mark_quiet(now, DEFAULT_STALE_AFTER);
    } else if s.quiet_for(now) > Duration::from_secs(20) {
        *session = None;
    }
}

/// Where a session's hooks are installed.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HookPlace {
    /// This computer (Windows itself, when nterm runs there).
    Local,
    /// A WSL distro.
    Wsl(String),
    /// Out of nterm's reach: another machine over SSH, or a container.
    Elsewhere,
}

/// Where the hooks of `session` are; `windows` when nterm runs on Windows.
fn hook_place(session: &ClaudeSession, windows: bool) -> HookPlace {
    match &session.wsl_distro {
        Some(distro) if windows => HookPlace::Wsl(distro.clone()),
        // Claude on Windows itself says `C:\...`.
        None if windows && session.cwd.as_deref().is_some_and(|c| c.starts_with('/')) => HookPlace::Elsewhere,
        _ => HookPlace::Local,
    }
}

/// The place whose hooks are older than this nterm's, going by what `session`
/// sent. `updated` says when nterm last updated a place: what a session sent
/// before that no longer counts.
pub fn outdated_hooks(session: &ClaudeSession, updated: &HashMap<HookPlace, SystemTime>, windows: bool) -> Option<HookPlace> {
    if session.status == Status::Ended || session.hook_version? >= HOOK_VERSION {
        return None;
    }
    let place = hook_place(session, windows);
    updated.get(&place).is_none_or(|at| session.updated_at > *at).then_some(place)
}

/// Whether the hooks in `dir` belong to one of `places`.
fn in_places(dir: &ClaudeDir, places: &[HookPlace]) -> bool {
    places.iter().any(|p| match (p, &dir.location) {
        (HookPlace::Local, ClaudeDirLocation::Local) => true,
        (HookPlace::Wsl(want), ClaudeDirLocation::Wsl { distro, .. }) => want.eq_ignore_ascii_case(distro),
        _ => false,
    })
}

/// A word for what the session does, for the command palette.
pub fn label(session: &ClaudeSession) -> &'static str {
    if session.no_news.is_some() { "quiet" } else { session.status.label() }
}

pub fn mark(session: &ClaudeSession) -> Option<ClaudeMark> {
    // Without news there's nothing to say that it still works.
    if session.no_news.is_some() {
        return Some(ClaudeMark::Idle);
    }
    match session.status {
        Status::Background => Some(ClaudeMark::Background),
        Status::Working => Some(ClaudeMark::Working),
        Status::WaitingForInput => Some(ClaudeMark::NeedsInput),
        Status::Idle => Some(ClaudeMark::Idle),
        Status::Ended => None,
    }
}

/// When the turn that a session finished, and you haven't seen, ended. It's news
/// until you look at the pane, or send Claude something there.
pub fn unread_after(unread: Option<SystemTime>, t: Transition, session: Option<&ClaudeSession>, watching: bool, now: SystemTime) -> Option<SystemTime> {
    if watching || session.is_none_or(|s| s.status == Status::Ended || s.in_turn()) {
        return None;
    }
    if t.finished { Some(now) } else { unread }
}

/// The mark of a session whose last turn you haven't seen, in place of the idle one.
fn unread_mark(session: &ClaudeSession) -> ClaudeMark {
    if session.error_text().is_some() { ClaudeMark::Failed } else { ClaudeMark::Done }
}

/// The mark of a tab: `panes` are the sessions in it, each with whether it's the
/// focused pane's and whether its last turn is unread. One that needs you comes
/// first, then what the focused pane is doing, then what's unread.
pub fn tab_mark(panes: &[(&ClaudeSession, bool, bool)]) -> Option<ClaudeMark> {
    let marks = || panes.iter().filter_map(|(s, focused, _)| Some((mark(s)?, *focused)));
    if marks().any(|(m, _)| m == ClaudeMark::NeedsInput) {
        return Some(ClaudeMark::NeedsInput);
    }
    let focused = marks().find(|(_, focused)| *focused).map(|(m, _)| m);
    let unread = || panes.iter().find(|(_, _, unread)| *unread).map(|(s, ..)| unread_mark(s));
    focused.filter(|m| *m != ClaudeMark::Idle).or_else(unread).or(focused).or_else(|| marks().next().map(|(m, _)| m))
}

/// A session that may want your attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    pub pane: nterm_term::PaneId,
    /// Since when it has needed your input.
    pub waiting: Option<SystemTime>,
    /// When its last turn ended, if you haven't seen that.
    pub unread: Option<SystemTime>,
}

impl Candidate {
    pub fn new(pane: nterm_term::PaneId, session: &ClaudeSession, unread: Option<SystemTime>) -> Self {
        let waiting = (session.status == Status::WaitingForInput).then_some(session.status_since);
        Self { pane, waiting, unread }
    }
}

/// Which pane to go to next from `current`: the one that has needed you longest,
/// else the one that finished first of those you haven't seen. From a pane that
/// needs you itself it's the next in line, so going on visits them all: those that
/// need you, those that finished, and then the first again.
pub fn next_attention(all: &[Candidate], current: Option<nterm_term::PaneId>) -> Option<nterm_term::PaneId> {
    let line = |since: fn(&Candidate) -> Option<SystemTime>| {
        let mut line: Vec<_> = all.iter().filter_map(|c| Some((since(c)?, c.pane))).collect();
        line.sort();
        line.into_iter().map(|(_, pane)| pane).collect::<Vec<_>>()
    };
    let mut line_up = line(|c| c.waiting);
    line_up.extend(line(|c| c.unread.filter(|_| c.waiting.is_none())));
    let here = line_up.iter().position(|p| Some(*p) == current).map_or(0, |i| i + 1);
    line_up.iter().cycle().skip(here).take(line_up.len()).find(|p| Some(**p) != current).copied()
}

/// What sessions outside the `current` pane want, for the status bar: "2 need you ·
/// 1 done", and whether any needs you. `None` when there's nothing.
pub fn attention_badge(all: &[Candidate], current: Option<nterm_term::PaneId>) -> Option<(String, bool)> {
    let count = |f: fn(&Candidate) -> bool| all.iter().filter(|c| Some(c.pane) != current && f(c)).count();
    let (waiting, done) = (count(|c| c.waiting.is_some()), count(|c| c.waiting.is_none() && c.unread.is_some()));
    let mut parts = Vec::new();
    if waiting > 0 {
        parts.push(format!("{waiting} {}", if waiting == 1 { "needs you" } else { "need you" }));
    }
    if done > 0 {
        parts.push(format!("{done} done"));
    }
    (!parts.is_empty()).then(|| (parts.join(" · "), waiting > 0))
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
    if let Some(m) = session.model_and_effort() {
        detail.push(m);
    }
    if let Some(c) = session.total_cost_usd {
        detail.push(format!("${c:.2}"));
    }
    if let Some(p) = session.context_percent {
        detail.push(format!("{p:.0}% context"));
    }
    detail.push(format!("{} for {}", label(session), ago(now.duration_since(session.status_since).unwrap_or_default())));
    if let Some(prompt) = &session.last_prompt {
        detail.push(format!("“{prompt}”"));
    }

    // Running subagents first, then the most recent finished ones.
    let mut subagents: Vec<(String, bool, String)> = session
        .subagents
        .iter()
        .filter(|a| !a.finished)
        .map(|a| {
            let mut label = a.label().to_string();
            if let Some(other) = session.agent_difference(a) {
                label.push_str(&format!(" ({other})"));
            }
            if let Some(act) = &a.activity {
                label.push_str(&format!(" — {act}"));
            }
            (label, true, ago(now.duration_since(a.started_at).unwrap_or_default()))
        })
        .collect();
    if let Some(w) = session.workflow() {
        subagents.insert(0, (w.label(), true, String::new()));
    }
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
    /// The hook that would wait for an answer from the side panel.
    Answer,
    StatusLine,
}

/// Whether this process is Claude Code's hook: started as `nterm-hook.exe` (the copy
/// the installer makes) or with `--claude-hook` / `--claude-statusline`.
pub fn hook_mode() -> Option<HookMode> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    hook_mode_of(&args, is_hook_exe())
}

fn hook_mode_of(args: &[String], hook_exe: bool) -> Option<HookMode> {
    let has = |arg: &str| args.iter().any(|a| a == arg);
    let mode = match args.first().map(String::as_str) {
        Some("--claude-statusline") => HookMode::StatusLine,
        Some("--claude-hook") => HookMode::Event,
        _ if hook_exe && has("--statusline") => HookMode::StatusLine,
        _ if hook_exe => HookMode::Event,
        _ => return None,
    };
    Some(if mode == HookMode::Event && has("--answer") { HookMode::Answer } else { mode })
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
    if mode == HookMode::Answer {
        // Only the script does that so far: the dialog stays, with nobody to wait for.
        return;
    }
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
        HookMode::Answer => None,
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

/// Reinstalls the hooks in `places`, where they are installed already: returns
/// the report text. Running sessions pick the change up by themselves.
pub fn update_hooks(places: &[HookPlace]) -> String {
    let distros: Vec<&str> = places.iter().filter_map(|p| if let HookPlace::Wsl(d) = p { Some(d.as_str()) } else { None }).collect();
    let mut dirs = nterm_claude::install::candidate_claude_dirs(&distros);
    dirs.retain(|d| in_places(d, places) && nterm_claude::install::hooks_installed(&d.path));
    install_in(&dirs, false)
}

/// What to say about an update, from its report.
pub fn update_result(report: &str) -> Result<&'static str, &'static str> {
    if report.contains(": failed: ") {
        Err("Claude hooks: something failed, see nterm.log")
    } else if report.starts_with("No Claude") {
        Err("These hooks aren't where nterm looks: run nterm --install-claude-hooks")
    } else {
        Ok("Claude Code hooks updated, also for running sessions")
    }
}

/// `nterm --install-claude-hooks` / `--uninstall-claude-hooks`: returns the report text.
pub fn run_installer(uninstall: bool, distros: &[String]) -> String {
    let names: Vec<&str> = distros.iter().map(String::as_str).collect();
    install_in(&nterm_claude::install::candidate_claude_dirs(&names), uninstall)
}

fn install_in(dirs: &[ClaudeDir], uninstall: bool) -> String {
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

/// What to type to start Claude Code on `task` in the git worktree `name`, with the
/// `args` of the config, and in `mode` if you asked for it.
pub fn agent_command(kind: nterm_config::ProfileKind, args: &[String], mode: Option<&str>, name: &str, task: &str) -> String {
    let mut out = String::from("claude");
    let mut add = |arg: &str| {
        out.push(' ');
        out.push_str(arg);
    };
    for arg in args {
        // Some shells split words at more than spaces: quote all but the plainest.
        let plain = !arg.is_empty() && arg.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        add(&if plain { arg.clone() } else { crate::input::shell_quote(kind, arg) });
    }
    if let Some(flag) = mode.and_then(crate::session::mode_flag) {
        add(flag);
    }
    // Last, so that an argument that takes several values can't swallow the task.
    add(&format!("--worktree {name}"));
    let task = task.trim();
    if !task.is_empty() {
        // "- fix it" is a task, not an option.
        let space = if task.starts_with('-') { " " } else { "" };
        add(&crate::input::shell_quote(kind, &format!("{space}{task}")));
    }
    out
}

/// The offer to start an agent in the mode of the session you are in; `None` when
/// that's the mode it gets anyway.
pub fn same_mode_label(mode: &str) -> Option<String> {
    crate::session::mode_flag(mode)?;
    let says = if mode == "bypassPermissions" { "skips ALL permission checks" } else { mode };
    Some(format!("Same mode as this session: {says}"))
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

    fn apply(s: &mut Option<ClaudeSession>, now: SystemTime, events: &[&str]) -> Transition {
        apply_payloads(s, events.iter().map(|e| payload(e)).collect(), now)
    }

    #[test]
    fn finished_means_nothing_is_left_to_wait_for() {
        const DONE: Transition = Transition { finished: true, needs_input: false };
        let now = SystemTime::now();
        let prompt = r#"{"hook_event_name":"UserPromptSubmit","session_id":"a","prompt":"go"}"#;
        let busy = r#"{"hook_event_name":"Stop","session_id":"a","background_tasks":[{"id":"x","type":"subagent"}]}"#;
        let stop = r#"{"hook_event_name":"Stop","session_id":"a","background_tasks":[{"id":"y","type":"shell"}]}"#;
        let agent_done = r#"{"hook_event_name":"SubagentStop","session_id":"a","agent_id":"x","agent_type":"Explore","background_tasks":[]}"#;
        let mut s = None;
        assert_eq!(apply(&mut s, now, &[prompt, busy]), Transition::default());
        assert_eq!(mark(s.as_ref().unwrap()), Some(ClaudeMark::Background));
        assert_eq!(label(s.as_ref().unwrap()), "waiting");
        // The agent ending isn't Claude being done: it reports to it first.
        assert_eq!(apply(&mut s, now, &[agent_done]), Transition::default());
        let report = r#"{"hook_event_name":"UserPromptSubmit","session_id":"a","prompt":"<task-notification> <task-id>x</task-id>"}"#;
        assert_eq!(apply(&mut s, now, &[report, stop]), DONE);

        // Compacting while idle, and stopping it yourself, finish nothing.
        let compact = [r#"{"hook_event_name":"PreCompact","session_id":"a","trigger":"auto"}"#, r#"{"hook_event_name":"PostCompact","session_id":"a","trigger":"auto"}"#];
        assert_eq!(apply(&mut s, now, &compact), Transition::default());
        assert_eq!(apply(&mut s, now, &[prompt, r#"{"hook_event_name":"Interrupt","session_id":"a"}"#]), Transition::default());
        // Nor does starting again where Claude was killed, or another session.
        assert_eq!(apply(&mut s, now, &[prompt, r#"{"hook_event_name":"SessionStart","session_id":"a","source":"resume"}"#]), Transition::default());
        assert_eq!(apply(&mut s, now, &[prompt, r#"{"hook_event_name":"SessionStart","session_id":"b","source":"clear"}"#]), Transition::default());
        // An answered question isn't asked again by an agent's events.
        let ask = r#"{"hook_event_name":"PreToolUse","session_id":"b","tool_name":"AskUserQuestion","tool_use_id":"q"}"#;
        assert!(apply(&mut s, now, &[ask]).needs_input);
        let agent = r#"{"hook_event_name":"PreToolUse","session_id":"b","agent_id":"x","agent_type":"Explore","tool_name":"Read"}"#;
        assert_eq!(apply(&mut s, now, &[agent, ask]), Transition::default());
    }

    /// The order recorded with Claude Code 2.1.354, which says nothing when it
    /// gets to a message you sent while it worked.
    #[test]
    fn a_queued_message_finishes_once() {
        const DONE: Transition = Transition { finished: true, needs_input: false };
        let event = |name: &str| format!(r#"{{"hook_event_name":"{name}","session_id":"a","hook_version":{HOOK_VERSION},"prompt":"go","background_tasks":[]}}"#);
        let (prompt, stop, interrupt) = (event("UserPromptSubmit"), event("Stop"), event("Interrupt"));
        let now = SystemTime::now();
        let mut s = None;
        // Sent at once with Esc.
        assert_eq!(apply(&mut s, now, &[&prompt, &prompt, &interrupt]), Transition::default());
        assert_eq!(mark(s.as_ref().unwrap()), Some(ClaudeMark::Working));
        assert_eq!(apply(&mut s, now, &[&stop]), DONE);
        // Left to wait for its turn.
        assert_eq!(apply(&mut s, now, &[&prompt, &prompt, &stop]), Transition::default());
        assert_eq!(mark(s.as_ref().unwrap()), Some(ClaudeMark::Working));
        assert_eq!(apply(&mut s, now, &[&stop]), DONE);
        assert_eq!(mark(s.as_ref().unwrap()), Some(ClaudeMark::Idle));
    }

    #[test]
    fn what_the_hook_executable_is_started_for() {
        let mode = |line: &str, hook_exe| hook_mode_of(&line.split_whitespace().map(String::from).collect::<Vec<_>>(), hook_exe);
        for exe in [true, false] {
            assert_eq!(mode("--claude-hook", exe), Some(HookMode::Event));
            assert_eq!(mode("--claude-statusline", exe), Some(HookMode::StatusLine));
            // Its answer is to leave at once, and never to open a window.
            assert_eq!(mode("--claude-hook --answer", exe), Some(HookMode::Answer));
        }
        assert_eq!(mode("--answer", true), Some(HookMode::Answer));
        assert_eq!((mode("", true), mode("--statusline", true)), (Some(HookMode::Event), Some(HookMode::StatusLine)));
        assert_eq!((mode("", false), mode("--answer", false), mode("-p Ubuntu", false)), (None, None, None));
    }

    #[test]
    fn silent_sessions_stay() {
        let start = SystemTime::now();
        let after = |m: u64| start + Duration::from_secs(m * 60);
        let mut s = None;
        apply(&mut s, start, &[r#"{"hook_event_name":"UserPromptSubmit","session_id":"a","prompt":"go"}"#]);
        expire(&mut s, after(14));
        assert_eq!(mark(s.as_ref().unwrap()), Some(ClaudeMark::Working));
        expire(&mut s, after(16));
        let quiet = s.as_ref().expect("a long build is silent too");
        assert_eq!((mark(quiet), label(quiet), quiet.activity().as_str()), (Some(ClaudeMark::Idle), "quiet", "no news for 16m"));
        let t = apply(&mut s, after(17), &[r#"{"hook_event_name":"Stop","session_id":"a"}"#]);
        assert!(t.finished);
        apply(&mut s, after(18), &[r#"{"hook_event_name":"SessionEnd","session_id":"a"}"#]);
        expire(&mut s, after(19));
        assert!(s.is_none());
    }

    /// A session after these events, and what the last of them changed.
    fn after(events: &[&str], now: SystemTime) -> (ClaudeSession, Transition) {
        let mut s = None;
        let t = events.iter().map(|e| apply_payloads(&mut s, vec![payload(e)], now)).last();
        (s.unwrap(), t.unwrap())
    }

    const PROMPT: &str = r#"{"hook_event_name":"UserPromptSubmit","session_id":"a","prompt":"go"}"#;
    const STOP: &str = r#"{"hook_event_name":"Stop","session_id":"a","last_assistant_message":"Done."}"#;
    const FAILED: &str = r#"{"hook_event_name":"StopFailure","session_id":"a","error":"overloaded"}"#;
    const ASK: &str = r#"{"hook_event_name":"PermissionRequest","session_id":"a","tool_name":"Bash","tool_input":{"command":"ls"}}"#;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn agents_get_the_configured_arguments_and_the_mode_only_when_asked() {
        use nterm_config::ProfileKind::*;
        assert_eq!(agent_command(Wsl, &[], None, "fix-it", " fix it "), "claude --worktree fix-it 'fix it'");
        assert_eq!(agent_command(Wsl, &[], None, "agent", ""), "claude --worktree agent");
        assert_eq!(agent_command(Wsl, &[], Some("bypassPermissions"), "a", "a"), "claude --dangerously-skip-permissions --worktree a 'a'");
        assert_eq!(agent_command(Wsl, &[], Some("plan"), "a", ""), "claude --permission-mode plan --worktree a");
        // Unknown modes don't reach the shell.
        assert_eq!(agent_command(Wsl, &[], Some("x; rm"), "a", ""), "claude --worktree a");
        let a = args(&["--model", "opus", "--add-dir", "~/my $HOME", ""]);
        assert_eq!(agent_command(Wsl, &a, None, "a", "it's"), r"claude --model opus --add-dir '~/my $HOME' '' --worktree a 'it'\''s'");
        assert_eq!(agent_command(PowerShell, &a, None, "a", "it's"), "claude --model opus --add-dir '~/my $HOME' '' --worktree a 'it''s'");
        assert_eq!(agent_command(Cmd, &a, None, "a", "a & b"), r#"claude --model opus --add-dir "~/my $HOME" "" --worktree a "a & b""#);
        // Your own profile for a shell gets that shell's quotes.
        let own = |command: &str| agent_command(nterm_config::Profile { command: command.into(), ..Default::default() }.shell_kind(), &[], None, "a", "why does `make` fail in $HOME");
        assert_eq!([own("wsl.exe"), own("bash")], [(); 2].map(|()| "claude --worktree a 'why does `make` fail in $HOME'"));
        assert_eq!(own(r"C:\Windows\System32\cmd.exe"), "claude --worktree a \"why does `make` fail in $HOME\"");
        // A task can't add options.
        assert_eq!(agent_command(Wsl, &[], None, "a", "--dangerously-skip-permissions"), "claude --worktree a ' --dangerously-skip-permissions'");
    }

    #[test]
    fn the_same_mode_is_offered_when_it_differs() {
        assert_eq!(same_mode_label("default"), None);
        assert_eq!(same_mode_label("who knows"), None);
        assert_eq!(same_mode_label("plan").unwrap(), "Same mode as this session: plan");
        assert!(same_mode_label("bypassPermissions").unwrap().contains("skips ALL permission checks"));
    }

    /// Real shells hand each argument on as it is.
    #[cfg(unix)]
    #[test]
    fn posix_shells_pass_the_arguments_on() {
        let hard = args(&["--append-system-prompt", "it's \"$HOME\" `id` $(id) \\ *", "a;b&c|d>e", "~", "#x", "!!"]);
        let command = agent_command(nterm_config::ProfileKind::Unix, &hard, None, "w", "don't $(touch x)\nstop");
        let mut want = hard.clone();
        want.extend(args(&["--worktree", "w", "don't $(touch x) stop"]));
        for shell in ["sh", "bash"] {
            let script = format!("claude() {{ printf '%s\\n' \"$@\"; }}\n{command}\n");
            let Ok(out) = std::process::Command::new(shell).args(["-c", &script]).output() else { continue };
            assert_eq!(String::from_utf8_lossy(&out.stdout).lines().collect::<Vec<_>>(), want, "{shell}");
        }
    }

    #[test]
    fn a_finished_turn_is_unread_until_you_look() {
        let now = SystemTime::now();
        let (done, t) = after(&[PROMPT, STOP], now);
        assert!(t.finished);
        let none = Transition::default();
        assert_eq!(unread_after(None, t, Some(&done), false, now), Some(now));
        assert_eq!(unread_after(None, t, Some(&done), true, now), None, "you saw it");
        // It stays, with the time it finished, until you look.
        let later = now + Duration::from_secs(60);
        assert_eq!(unread_after(Some(now), none, Some(&done), false, later), Some(now));
        assert_eq!(unread_after(Some(now), none, Some(&done), true, later), None);
        // A new prompt, or the session going away, makes it old news.
        let (again, t) = after(&[PROMPT, STOP, PROMPT], now);
        assert_eq!(unread_after(Some(now), t, Some(&again), false, later), None);
        assert_eq!(unread_after(Some(now), none, None, false, later), None);
        let mut ended = done.clone();
        ended.end(later);
        assert_eq!(unread_after(Some(now), none, Some(&ended), false, later), None);
    }

    #[test]
    fn a_tab_shows_what_matters_most() {
        let now = SystemTime::now();
        let (idle, work, ask, failed) = (after(&[PROMPT, STOP], now).0, after(&[PROMPT], now).0, after(&[PROMPT, ASK], now).0, after(&[PROMPT, FAILED], now).0);
        assert_eq!(tab_mark(&[]), None);
        assert_eq!(tab_mark(&[(&idle, true, false)]), Some(ClaudeMark::Idle));
        assert_eq!(tab_mark(&[(&idle, true, true)]), Some(ClaudeMark::Done));
        assert_eq!(tab_mark(&[(&failed, true, true)]), Some(ClaudeMark::Failed));
        assert_eq!(tab_mark(&[(&work, true, false), (&idle, false, true)]), Some(ClaudeMark::Working));
        assert_eq!(tab_mark(&[(&idle, true, false), (&idle, false, true)]), Some(ClaudeMark::Done));
        assert_eq!(tab_mark(&[(&work, true, false), (&ask, false, false)]), Some(ClaudeMark::NeedsInput));
        // Next to a focused shell, the first session's.
        assert_eq!(tab_mark(&[(&work, false, false), (&idle, false, false)]), Some(ClaudeMark::Working));
    }

    #[test]
    fn next_goes_to_who_waits_longest_then_to_what_is_unread() {
        let at = |s| Some(SystemTime::UNIX_EPOCH + Duration::from_secs(s));
        let c = |pane, waiting, unread| Candidate { pane, waiting, unread };
        let all = [c(1, at(30), None), c(2, None, at(5)), c(3, at(10), None), c(4, at(20), None), c(5, None, at(2)), c(6, None, None)];
        assert_eq!(next_attention(&all, Some(6)), Some(3));
        // Pressed again and again it visits all that wait, then the unread ones, the
        // oldest first. Each of those is seen then.
        assert_eq!([Some(3), Some(4), Some(1)].map(|p| next_attention(&all, p)), [Some(4), Some(1), Some(5)]);
        let mut left = all.to_vec();
        let mut here = Some(6);
        let visited = [(); 8].map(|()| {
            here = next_attention(&left, here);
            left.iter_mut().filter(|c| Some(c.pane) == here).for_each(|c| c.unread = None);
            here.unwrap()
        });
        assert_eq!(visited, [3, 4, 1, 5, 3, 4, 1, 2]);
        // Only this pane waits: on to the unread ones, the oldest first.
        assert_eq!(next_attention(&[all[1], all[2], all[4]], Some(3)), Some(5));
        assert_eq!(next_attention(&[all[1], all[4]], Some(5)), Some(2));
        // Nothing elsewhere.
        assert_eq!(next_attention(&[all[2], all[5]], Some(3)), None);
        assert_eq!(next_attention(&[], None), None);
    }

    #[test]
    fn the_badge_counts_other_panes() {
        let now = Some(SystemTime::now());
        let c = |pane, waiting, unread| Candidate { pane, waiting, unread };
        let all = [c(1, now, None), c(2, now, None), c(3, None, now), c(4, None, None)];
        assert_eq!(attention_badge(&all, Some(4)), Some(("2 need you · 1 done".into(), true)));
        assert_eq!(attention_badge(&all, Some(1)), Some(("1 needs you · 1 done".into(), true)));
        assert_eq!(attention_badge(&all[2..], Some(4)), Some(("1 done".into(), false)));
        assert_eq!(attention_badge(&all[2..], Some(3)), None);
    }

    #[test]
    fn when_the_shell_has_taken_over() {
        assert!([129, 130, 134, 137, 139, 143].iter().all(|c| left_to_the_shell(Some(Some(*c)))), "killed");
        assert!(left_to_the_shell(Some(Some(1))), "killed on Windows");
        assert!(left_to_the_shell(Some(Some(-1073741819))), "crashed there");
        assert!(!left_to_the_shell(Some(Some(0))), "Claude says so when it quits: suspended in fish, or tmux detached");
        assert!(!left_to_the_shell(Some(Some(255))), "ssh lost the connection");
        assert!(!left_to_the_shell(None), "no command ended, or the shell doesn't say");
        assert!(!left_to_the_shell(Some(None)), "ended somehow");
        assert!(!left_to_the_shell(Some(Some(148))), "Ctrl+Z on Linux");
        assert!(!left_to_the_shell(Some(Some(146))), "Ctrl+Z on macOS");
    }

    #[test]
    fn outdated_hooks_and_where_they_are() {
        let now = SystemTime::now();
        let mut updated = HashMap::new();
        let session = |fields: &str| {
            let mut s = None;
            apply(&mut s, now, &[&format!(r#"{{"hook_event_name":"UserPromptSubmit","session_id":"a","prompt":"go"{fields}}}"#)]);
            s.unwrap()
        };
        let wsl = session(r#","cwd":"/src","wsl_distro":"Ubuntu""#);
        assert_eq!(outdated_hooks(&wsl, &updated, true), Some(HookPlace::Wsl("Ubuntu".into())));
        assert_eq!(outdated_hooks(&wsl, &updated, false), Some(HookPlace::Local), "nterm in the same distro");
        assert_eq!(outdated_hooks(&session(r#","cwd":"C:\\src""#), &updated, true), Some(HookPlace::Local));
        assert_eq!(outdated_hooks(&session(r#","cwd":"/src""#), &updated, true), Some(HookPlace::Elsewhere));
        assert_eq!(outdated_hooks(&session(&format!(r#","hook_version":{HOOK_VERSION}"#)), &updated, true), None);
        // Updated since: only what it sends from now on counts.
        updated.insert(HookPlace::Wsl("Ubuntu".into()), now + Duration::from_secs(1));
        assert_eq!(outdated_hooks(&wsl, &updated, true), None);

        let dir = |location| ClaudeDir { path: "/x".into(), location, exists: true };
        let ubuntu = dir(ClaudeDirLocation::Wsl { distro: "ubuntu".into(), user: "me".into() });
        assert!(in_places(&ubuntu, &[HookPlace::Wsl("Ubuntu".into())]));
        assert!(!in_places(&ubuntu, &[HookPlace::Local, HookPlace::Elsewhere, HookPlace::Wsl("Debian".into())]));
        assert!(in_places(&dir(ClaudeDirLocation::Local), &[HookPlace::Local]));

        assert!(update_result("WSL Ubuntu (me): /x/settings.json\n  already up to date\n").is_ok());
        assert!(update_result("Windows: failed: no space\n").is_err());
        assert!(update_result("No Claude Code config found\n").is_err());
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
