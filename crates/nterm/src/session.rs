//! The window's tabs, splits and directories, saved so the next start can reopen them.
//!
//! The running nterm rewrites `session.json` (next to config.toml) every few seconds
//! and once more when the window closes. The file names the process that writes it, so
//! a second nterm started while the first is still running starts with a plain tab and
//! leaves the session alone. A minute after the first one is gone the second starts
//! saving its own tabs there, and the first one's move to `session.prev.json`, for the
//! next nterm to reopen. A window goes on saving to the file it was restored from.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

use nterm_claude::ClaudeSession;
use nterm_term::{PaneId, Signals};
use serde::{Deserialize, Serialize};

use crate::panes::Dir;

/// How often the running window saves.
pub const SAVE_EVERY: Duration = Duration::from_secs(5);
/// How old a `running` file has to be to count as left behind by a crash, when it
/// doesn't say which process it belongs to (nterm 0.17 and older).
const STALE_AFTER: Duration = Duration::from_secs(20);
/// How long a window that was already open leaves the file of one that closed or
/// crashed alone: time to close them all, or to start nterm again and get those tabs back.
const TAKE_OVER_AFTER: Duration = Duration::from_secs(60);
/// How long a closed window's tabs come back in a second window. Older ones would be
/// a surprise there, and make room for newer ones.
const KEPT_FOR: Duration = Duration::from_secs(7 * 24 * 3600);
/// How far apart Claude sessions are resumed. Claude Code drops what its start hook says
/// if that comes before its screen is up, which happens to most of several that start at
/// once, and to far fewer at this distance (one in four at worst, when measured). Less did
/// no better, so one that reports in sooner doesn't bring the next one forward.
pub const RESUME_EVERY: Duration = Duration::from_secs(1);
/// How long a shell that doesn't report its directory gets before anything is typed.
const SHELL_SETTLES: Duration = Duration::from_millis(2500);
/// How long it gets to show a prompt: WSL may have to boot first. What's typed into shells
/// that take longer waits there, and all of it runs when they're up, however far apart it
/// was typed.
pub const SHELL_TAKES: Duration = Duration::from_secs(15);
/// The smallest the window gets, in logical pixels.
pub const MIN_SIZE: (f64, f64) = (420.0, 240.0);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    /// The window is still open (false after a clean close).
    pub running: bool,
    /// The nterm that saved this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Owner>,
    pub active: usize,
    pub maximized: bool,
    /// Window size in logical pixels.
    pub width: f64,
    pub height: f64,
    pub tabs: Vec<SavedTab>,
}

/// An nterm process. Process ids get reused, so its start time (Unix seconds) goes
/// with it; 0 when the system wouldn't say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    pub pid: u32,
    pub started: u64,
}

impl Owner {
    /// This process.
    pub fn me() -> Self {
        static ME: OnceLock<Owner> = OnceLock::new();
        *ME.get_or_init(|| {
            let pid = std::process::id();
            Owner { pid, started: nterm_sysmon::started(pid).unwrap_or(0) }
        })
    }
}

/// The window's size when it's neither maximized, minimized nor full screen, and
/// whether it's maximized.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shape {
    pub width: f64,
    pub height: f64,
    pub maximized: bool,
}

impl Shape {
    /// The shape to save for the window as it is now, given the last one. A minimized
    /// window says it's tiny and not maximized, and a full screen one fills the screen:
    /// neither is how it was left.
    pub fn remember(self, minimized: bool, maximized: bool, fullscreen: bool, (width, height): (f64, f64)) -> Self {
        if minimized {
            self
        } else if maximized {
            Shape { maximized: true, ..self }
        } else if fullscreen || !usable(width, height) {
            self
        } else {
            Shape { width, height, maximized: false }
        }
    }
}

/// Whether a window can have this size (give or take rounding to whole pixels).
fn usable(width: f64, height: f64) -> bool {
    width >= MIN_SIZE.0 - 1.0 && height >= MIN_SIZE.1 - 1.0
}

impl Session {
    /// How to open the window. nterm 0.17 and older saved a minimized window's size;
    /// `default` replaces that.
    pub fn shape(&self, default: (f64, f64)) -> Shape {
        let (width, height) = if usable(self.width, self.height) { (self.width, self.height) } else { default };
        Shape { width, height, maximized: self.maximized }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedTab {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub zoomed: bool,
    /// The focused pane, counting the tree's panes left to right.
    #[serde(default)]
    pub focus: usize,
    /// The tab's color, by name ("blue").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub tree: SavedNode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SavedNode {
    Pane {
        profile: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// The Claude Code session running there, to resume.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claude: Option<String>,
        /// The WSL distro Claude ran in, when the pane's own profile isn't WSL
        /// (`wsl` typed into PowerShell).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        distro: Option<String>,
        /// Claude's permission mode (`bypassPermissions` for `--dangerously-skip-permissions`),
        /// so it resumes the way it was started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        /// Starts that typed `claude --resume` without Claude ever reporting in.
        #[serde(default, skip_serializing_if = "is_zero")]
        tries: u32,
    },
    Split {
        dir: SavedDir,
        ratio: f32,
        a: Box<SavedNode>,
        b: Box<SavedNode>,
    },
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A restored pane's Claude session that hasn't reported in yet. It's saved as it was
/// until it does, so closing nterm before Claude is up doesn't lose it.
#[derive(Debug, Clone, PartialEq)]
pub struct Resuming {
    pub claude: String,
    pub cwd: Option<String>,
    pub distro: Option<String>,
    pub mode: Option<String>,
    /// [`SavedNode::Pane`]'s `tries`, as restored.
    pub tries: u32,
    /// The resume command was typed.
    pub typed: Option<Typed>,
    /// Whose screen the pane has shown since.
    pub screen: Screen,
}

/// Whose screen a pane shows after its resume command was typed, as far as that can be
/// told without word from Claude's hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Screen {
    /// Still the shell's.
    #[default]
    Shell,
    /// Claude's: the alternate screen came on, and nothing else was typed that could
    /// have done that.
    Claude,
    /// It could be anyone's.
    Unknown,
}

/// When a command was typed into a pane, and the pane's [`Signals`] by then.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Typed {
    pub at: Instant,
    pub finished: u64,
    pub prompts: u64,
}

impl Typed {
    pub fn now(signals: &Signals) -> Self {
        Self { at: Instant::now(), finished: signals.finished, prompts: signals.prompts }
    }
}

impl Resuming {
    /// A resume that didn't work isn't tried for ever. Where the shell marks its
    /// commands, [`Self::ended`] sees it fail; elsewhere this many starts are enough.
    const MAX_TRIES: u32 = 3;
    /// How long Claude gets to report in before a start counts as a try.
    const TRY_TAKES: Duration = Duration::from_secs(60);

    /// The Claude session to resume in a saved pane, and what to type for it.
    pub fn from_saved(node: &SavedNode) -> Option<(Self, String)> {
        let SavedNode::Pane { cwd, claude: Some(claude), distro, mode, tries, .. } = node else { return None };
        if *tries >= Self::MAX_TRIES {
            log::info!("not resuming Claude session {claude} again: it never started");
            return None;
        }
        let command = resume_command(claude, mode.as_deref())?;
        let resuming = Self { claude: claude.clone(), cwd: cwd.clone(), distro: distro.clone(), mode: mode.clone(), tries: *tries, typed: None, screen: Screen::Shell };
        Some((resuming, command))
    }

    /// The resume command is typed now, on the alternate screen (`alt`) or not.
    pub fn typed_at(&mut self, now: Typed, alt: bool) {
        self.typed = Some(now);
        self.screen = if alt { Screen::Unknown } else { Screen::Shell };
    }

    /// The pane is on the alternate screen now, or isn't. Once Claude has left it, what
    /// comes on next is another program's.
    pub fn watch(&mut self, alt: bool) {
        self.screen = self.screen_with(alt);
    }

    /// What [`Self::watch`] makes of it.
    pub fn screen_with(&self, alt: bool) -> Screen {
        match (self.screen, alt) {
            (Screen::Shell, true) if self.typed.is_some() => Screen::Claude,
            (Screen::Claude, false) => Screen::Unknown,
            (screen, _) => screen,
        }
    }

    /// You typed something into the pane. At the shell that may start any program.
    pub fn typed_after(&mut self, alt: bool) {
        self.watch(alt);
        if self.typed.is_some() && self.screen == Screen::Shell {
            self.screen = Screen::Unknown;
        }
    }

    /// The session to list while Claude is on the screen and hasn't said anything: all
    /// that's known is what was saved.
    pub fn session(&self, now: SystemTime) -> ClaudeSession {
        let mut session = ClaudeSession::new(now);
        session.session_id = Some(self.claude.clone());
        session.cwd = self.cwd.clone();
        session.wsl_distro = self.distro.clone();
        session.permission_mode = self.mode.clone();
        session.skip_permissions = self.mode.as_deref() == Some("bypassPermissions");
        session
    }

    /// The resume command ran and is over, with `finished` commands ended in the pane:
    /// Claude didn't start, or has been and gone.
    pub fn ended(&self, finished: u64) -> bool {
        self.typed.is_some_and(|t| finished > t.finished)
    }

    /// The shell shows that the resume command is still going, however long it takes:
    /// it marks where commands start, or it marks its prompts and there's been none
    /// since (the first one doesn't count, a slow shell shows it after the typing).
    pub fn running(&self, signals: &Signals) -> bool {
        let Some(typed) = self.typed else { return false };
        signals.command_started.is_some() || (signals.prompts > 0 && signals.prompts <= typed.prompts.max(1))
    }

    /// The pane to save. On the alternate screen (`alt`) something runs, most likely
    /// Claude: nothing says that it failed.
    pub fn saved(&self, profile: String, signals: &Signals, alt: bool, now: Instant) -> SavedNode {
        let waited = self.typed.is_some_and(|t| now.saturating_duration_since(t.at) >= Self::TRY_TAKES && !alt && !self.running(signals));
        SavedNode::Pane {
            profile,
            cwd: self.cwd.clone(),
            claude: Some(self.claude.clone()),
            distro: self.distro.clone(),
            mode: self.mode.clone(),
            tries: self.tries + u32::from(waited),
        }
    }
}

/// Whether a shell started `ago` reads what's typed: it `reported` its directory, or it
/// seems to be `at_prompt`, with the cursor after some text. (Messages that come before the
/// prompt end their lines.) One that never looks like it is believed after a while.
pub fn shell_is_up(reported: bool, at_prompt: bool, ago: Duration) -> bool {
    reported || ago >= if at_prompt { SHELL_SETTLES } else { SHELL_TAKES }
}

/// A pane whose resume command still has to be typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Waiting {
    pub pane: PaneId,
    /// It's in the active tab.
    pub active: bool,
    /// Its shell is up.
    pub ready: bool,
}

/// Which of the `waiting` panes to resume Claude in at `now`, if it's time for the next;
/// `last` is when one was resumed before.
pub fn next_resume(waiting: &[Waiting], last: Option<Instant>, now: Instant) -> Option<PaneId> {
    if last.is_some_and(|at| now.saturating_duration_since(at) < RESUME_EVERY) {
        return None;
    }
    // The others also wait for the active tab's shell to come up, for SHELL_TAKES at most.
    let active = waiting.iter().any(|w| w.active);
    waiting.iter().find(|w| w.active == active && w.ready).map(|w| w.pane)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SavedDir {
    Right,
    Down,
}

impl From<Dir> for SavedDir {
    fn from(d: Dir) -> Self {
        match d {
            Dir::Right => SavedDir::Right,
            Dir::Down => SavedDir::Down,
        }
    }
}

impl From<SavedDir> for Dir {
    fn from(d: SavedDir) -> Self {
        match d {
            SavedDir::Right => Dir::Right,
            SavedDir::Down => Dir::Down,
        }
    }
}

pub fn path() -> PathBuf {
    nterm_config::Config::path().with_file_name("session.json")
}

/// Who has the session file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holder {
    /// Nobody: its window closed.
    Free,
    Me,
    /// Another window, still running.
    Other,
    /// A window that went away without closing.
    Crashed,
}

/// Who has `session`, last saved `age` ago. `started` looks up when a process started.
fn holder(session: &Session, age: Option<Duration>, me: Owner, started: &dyn Fn(u32) -> Option<u64>) -> Holder {
    if !session.running {
        return Holder::Free;
    }
    let alive = match session.owner {
        Some(owner) if owner == me => return Holder::Me,
        Some(owner) if owner.started != 0 => match started(owner.pid) {
            None => Some(false),
            Some(0) => None,
            // Some systems work the start time out from the clock, give or take a second.
            Some(at) => Some(at.abs_diff(owner.started) <= 2),
        },
        _ => None,
    };
    // Without a process to look at, a file saved just now has a window saving it.
    if alive.unwrap_or_else(|| age.is_some_and(|a| a < STALE_AFTER)) { Holder::Other } else { Holder::Crashed }
}

/// What a session file has in it.
enum Stored {
    Missing,
    /// There, but not to be read right now (a backup has it open, say): it may be
    /// anyone's.
    Unreadable,
    /// Not a session.
    Broken,
    Session(Session),
}

fn read(path: &Path) -> Stored {
    match std::fs::read(path) {
        Ok(json) => match serde_json::from_slice(&json) {
            Ok(session) => Stored::Session(session),
            Err(e) => {
                log::warn!("ignoring {}: {e}", path.display());
                Stored::Broken
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Stored::Missing,
        Err(e) => {
            log::warn!("could not read {}: {e}", path.display());
            Stored::Unreadable
        }
    }
}

/// The session file at `path`, and where its tabs go when another window takes it over.
fn files(path: &Path) -> [PathBuf; 2] {
    [path.to_path_buf(), path.with_extension("prev.json")]
}

/// How long ago `path` was written.
fn age(path: &Path) -> Option<Duration> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok())
}

/// The saved session to restore, unless other nterm windows are using them all. It
/// belongs to this window from here on.
pub fn load() -> Option<Session> {
    load_from(&path(), Owner::me(), &nterm_sysmon::started)
}

fn load_from(path: &Path, me: Owner, started: &dyn Fn(u32) -> Option<u64>) -> Option<Session> {
    let mut others = false;
    let mut free = Vec::new();
    for file in files(path) {
        let Stored::Session(session) = read(&file) else { continue };
        let age = age(&file);
        if holder(&session, age, me, started) == Holder::Other {
            others = true;
        } else if !session.tabs.is_empty() {
            free.push((file, session, age.unwrap_or_default()));
        }
    }
    if others {
        free.retain(|(_, _, age)| *age < KEPT_FOR);
    }
    let second = free.pop();
    let (file, mut session) = match (free.pop(), second) {
        (Some((_, a, a_age)), Some((file, b, b_age))) if goes_first((b.tabs.len(), b_age), (a.tabs.len(), a_age)) => (file, b),
        (Some((file, session, _)), _) | (None, Some((file, session, _))) => (file, session),
        (None, None) => {
            if others {
                log::info!("another nterm window owns the session; starting fresh");
            }
            return None;
        }
    };
    // Say so right away: an nterm started in the next few seconds would restore the
    // same tabs, and resume the same Claude sessions.
    session.running = true;
    session.owner = Some(me);
    save_to(&file, &session);
    Some(session)
}

/// Whether session `a` is the one to reopen rather than `b`, given how many tabs each
/// has and how long ago it was saved: the last one used, or the one with more tabs if
/// their windows were closed together.
fn goes_first(a: (usize, Duration), b: (usize, Duration)) -> bool {
    if a.1.abs_diff(b.1) < TAKE_OVER_AFTER { a.0 > b.0 } else { a.1 < b.1 }
}

/// Save this window's tabs, if there's a file for them: its own, or that of a window
/// that's gone.
pub fn save(session: &Session) {
    save_for(&path(), Owner::me(), &nterm_sysmon::started, session);
}

fn save_for(path: &Path, me: Owner, started: &dyn Fn(u32) -> Option<u64>, session: &Session) -> bool {
    let Some(file) = file_for(path, me, started) else { return false };
    save_to(&file, session);
    true
}

/// The file this window saves to. Taking over from a window that's gone moves that
/// one's tabs out of the way; while there's nowhere to put them, this window isn't saved.
fn file_for(path: &Path, me: Owner, started: &dyn Fn(u32) -> Option<u64>) -> Option<PathBuf> {
    let [main, prev] = files(path);
    let last = match read(&main) {
        Stored::Session(session) if session.owner == Some(me) => return Some(main),
        Stored::Session(session) => Some(session),
        Stored::Missing | Stored::Broken => None,
        Stored::Unreadable => return None,
    };
    let kept = match read(&prev) {
        Stored::Session(session) if session.owner == Some(me) => return Some(prev),
        Stored::Session(session) => Some(session),
        Stored::Missing | Stored::Broken => None,
        Stored::Unreadable => return None,
    };
    let Some(last) = last else { return Some(main) };
    let last_age = age(&main);
    if holder(&last, last_age, me, started) == Holder::Other || last_age.is_some_and(|a| a < TAKE_OVER_AFTER) {
        return None;
    }
    if let Some(kept) = kept {
        let kept_age = age(&prev);
        if holder(&kept, kept_age, me, started) == Holder::Other || kept_age.is_none_or(|a| a < KEPT_FOR) {
            return None;
        }
    }
    std::fs::rename(&main, &prev).inspect_err(|e| log::warn!("could not keep {}: {e}", main.display())).ok()?;
    Some(main)
}

fn save_to(path: &Path, session: &Session) {
    let Ok(json) = serde_json::to_string_pretty(session) else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Write then rename, so a crash mid-write can't leave half a file.
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, path)) {
        log::warn!("could not save {}: {e}", path.display());
    }
}

/// Forget this window's session (every tab was closed, so the next start is a fresh
/// one). Another window's stays.
pub fn clear() {
    clear_for(&path(), Owner::me());
}

fn clear_for(path: &Path, me: Owner) {
    for file in files(path) {
        if matches!(read(&file), Stored::Session(s) if s.owner == Some(me)) {
            let _ = std::fs::remove_file(file);
        }
    }
}

/// A Claude Code session id is a UUID; anything else in the file is ignored rather
/// than typed into a shell.
pub fn valid_claude_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// What to type to resume Claude session `id`, in the permission mode it had.
/// Only known modes become flags: the file is typed into a shell.
pub fn resume_command(id: &str, mode: Option<&str>) -> Option<String> {
    if !valid_claude_id(id) {
        return None;
    }
    let flag = mode.and_then(mode_flag).map(|f| format!(" {f}")).unwrap_or_default();
    Some(format!("claude --resume {id}{flag}"))
}

/// The arguments that start Claude Code in this permission mode; `None` for the
/// default one and those nterm doesn't know.
pub fn mode_flag(mode: &str) -> Option<&'static str> {
    Some(match mode {
        "bypassPermissions" => "--dangerously-skip-permissions",
        "acceptEdits" => "--permission-mode acceptEdits",
        "plan" => "--permission-mode plan",
        "auto" => "--permission-mode auto",
        "dontAsk" => "--permission-mode dontAsk",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_json() {
        let session = Session {
            running: true,
            owner: Some(Owner { pid: 4321, started: 1_800_000_000 }),
            active: 1,
            maximized: false,
            width: 1280.0,
            height: 800.0,
            tabs: vec![
                SavedTab { name: None, zoomed: false, focus: 0, color: None, tree: SavedNode::Pane { profile: "Ubuntu".into(), cwd: Some("/home/me".into()), claude: None, distro: None, mode: None, tries: 0 } },
                SavedTab {
                    name: Some("work".into()),
                    zoomed: true,
                    focus: 1,
                    color: Some("blue".into()),
                    tree: SavedNode::Split {
                        dir: SavedDir::Right,
                        ratio: 0.6,
                        a: Box::new(SavedNode::Pane { profile: "PowerShell".into(), cwd: Some(r"C:\src".into()), claude: None, distro: None, mode: None, tries: 0 }),
                        b: Box::new(SavedNode::Pane {
                            profile: "Ubuntu".into(),
                            cwd: None,
                            claude: Some("0b9a7c4e-1f2d-4e5a-9c3b-7d8e6f5a4b3c".into()),
                            distro: Some("Ubuntu".into()),
                            mode: Some("bypassPermissions".into()),
                            tries: 1,
                        }),
                    },
                },
            ],
        };
        let json = serde_json::to_string(&session).unwrap();
        assert!(json.contains(r#""kind":"split""#) && json.contains(r#""dir":"right""#));
        assert_eq!(serde_json::from_str::<Session>(&json).unwrap(), session);
    }

    #[test]
    fn reads_sessions_saved_before_distro() {
        let json = r#"{"kind":"pane","profile":"Windows PowerShell","cwd":"/home/me/src","claude":"abc"}"#;
        let node: SavedNode = serde_json::from_str(json).unwrap();
        assert_eq!(node, SavedNode::Pane { profile: "Windows PowerShell".into(), cwd: Some("/home/me/src".into()), claude: Some("abc".into()), distro: None, mode: None, tries: 0 });
    }

    #[test]
    fn resumes_in_the_same_permission_mode() {
        let id = "0b9a7c4e-1f2d-4e5a-9c3b-7d8e6f5a4b3c";
        assert_eq!(resume_command(id, Some("bypassPermissions")).unwrap(), format!("claude --resume {id} --dangerously-skip-permissions"));
        assert_eq!(resume_command(id, Some("plan")).unwrap(), format!("claude --resume {id} --permission-mode plan"));
        assert_eq!(resume_command(id, Some("default")).unwrap(), format!("claude --resume {id}"));
        assert_eq!(resume_command(id, Some("x; rm -rf ~")).unwrap(), format!("claude --resume {id}"));
        assert_eq!(resume_command(id, None).unwrap(), format!("claude --resume {id}"));
        assert!(resume_command("x; rm", None).is_none());
    }

    #[test]
    fn claude_ids() {
        assert!(valid_claude_id("0b9a7c4e-1f2d-4e5a-9c3b-7d8e6f5a4b3c"));
        assert!(!valid_claude_id("x; rm -rf ~"));
        assert!(!valid_claude_id(""));
    }

    const ME: Owner = Owner { pid: 10, started: 1_800_000_000 };
    const THEM: Owner = Owner { pid: 20, started: 1_800_000_100 };
    const NEXT: Owner = Owner { pid: 30, started: 1_800_000_200 };

    fn session(running: bool, owner: Option<Owner>) -> Session {
        let tree = SavedNode::Pane { profile: "Ubuntu".into(), cwd: Some("/home/me/src".into()), claude: None, distro: None, mode: None, tries: 0 };
        let tab = SavedTab { name: None, zoomed: false, focus: 0, color: None, tree };
        Session { running, owner, active: 0, maximized: false, width: 1280.0, height: 800.0, tabs: vec![tab] }
    }

    /// An empty directory for a session file, removed afterwards.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nterm-session-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("session.json")
        }

        /// Make the files look saved this much longer ago.
        fn aged(&self, by: Duration) {
            for file in files(&self.file()).iter().filter(|f| f.exists()) {
                let at = std::fs::metadata(file).unwrap().modified().unwrap();
                std::fs::File::options().write(true).open(file).unwrap().set_modified(at - by).unwrap();
            }
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn nobody(_: u32) -> Option<u64> {
        None
    }

    fn them_alive(pid: u32) -> Option<u64> {
        (pid == THEM.pid).then_some(THEM.started)
    }

    fn me_alive(pid: u32) -> Option<u64> {
        (pid == ME.pid).then_some(ME.started)
    }

    /// A session with this many tabs.
    fn tabs(n: usize, running: bool, owner: Owner) -> Session {
        let one = session(running, Some(owner));
        Session { tabs: vec![one.tabs[0].clone(); n], ..one }
    }

    /// How many tabs a window started now gets (0: a plain one).
    fn start(dir: &Dir, me: Owner, started: &dyn Fn(u32) -> Option<u64>) -> usize {
        load_from(&dir.file(), me, started).map_or(0, |s| s.tabs.len())
    }

    #[test]
    fn restarting_right_after_a_crash_restores_the_tabs() {
        let dir = Dir::new("crash");
        save_to(&dir.file(), &session(true, Some(THEM)));
        let got = load_from(&dir.file(), ME, &nobody).expect("the owner is dead");
        assert_eq!(got.tabs, session(true, None).tabs);
        // It's this window's now, and nobody else's.
        assert!(save_for(&dir.file(), ME, &nobody, &got));
        assert!(load_from(&dir.file(), THEM, &me_alive).is_none());
    }

    #[test]
    fn a_running_window_keeps_its_session() {
        let dir = Dir::new("live");
        save_to(&dir.file(), &session(true, Some(THEM)));
        // Even one that hasn't saved for a while: the computer slept, say.
        dir.aged(Duration::from_secs(3600));
        assert!(load_from(&dir.file(), ME, &them_alive).is_none());
        assert!(!save_for(&dir.file(), ME, &them_alive, &session(true, Some(ME))));
        // Another process with the same id, started later, isn't that window.
        let reused = |pid: u32| (pid == THEM.pid).then_some(THEM.started + 500);
        assert!(load_from(&dir.file(), ME, &reused).is_some());
    }

    #[test]
    fn a_second_window_takes_over_when_the_first_is_gone() {
        for running in [false, true] {
            let dir = Dir::new("second");
            assert!(save_for(&dir.file(), THEM, &nobody, &tabs(10, true, THEM)), "no file yet");
            assert!(!save_for(&dir.file(), ME, &them_alive, &tabs(1, true, ME)));
            // The first closes, or crashes. The second leaves it time to come back.
            save_to(&dir.file(), &tabs(10, running, THEM));
            assert!(!save_for(&dir.file(), ME, &nobody, &tabs(1, true, ME)));
            dir.aged(TAKE_OVER_AFTER);
            assert!(save_for(&dir.file(), ME, &nobody, &tabs(1, true, ME)));
            assert!(save_for(&dir.file(), ME, &nobody, &tabs(2, true, ME)));
            // Started again after all, the first gets its tabs back, and both are saved.
            assert_eq!(start(&dir, NEXT, &me_alive), 10);
            let both = |pid: u32| me_alive(pid).or((pid == NEXT.pid).then_some(NEXT.started));
            assert!(save_for(&dir.file(), ME, &both, &tabs(3, true, ME)));
            assert!(save_for(&dir.file(), NEXT, &both, &tabs(11, true, NEXT)));
            assert_eq!(start(&dir, THEM, &both), 0);
            // Closed together, the one with more tabs is first, however often.
            assert!(save_for(&dir.file(), NEXT, &both, &tabs(11, false, NEXT)));
            assert!(save_for(&dir.file(), ME, &both, &tabs(3, false, ME)));
            for pid in 40..43 {
                let me = Owner { pid, ..NEXT };
                assert_eq!(start(&dir, me, &nobody), 11);
                dir.aged(Duration::from_secs(3600));
                assert!(save_for(&dir.file(), me, &nobody, &tabs(11, false, me)));
            }
            // And the other comes back in a second window.
            assert_eq!(start(&dir, THEM, &nobody), 11);
            assert_eq!(start(&dir, Owner { pid: 50, ..NEXT }, &them_alive), 3);
        }
    }

    #[test]
    fn closing_all_windows_keeps_the_first_ones_tabs() {
        let dir = Dir::new("all");
        save_to(&dir.file(), &tabs(10, true, THEM));
        // "Close all windows": the first closes, then the second saves on its way out.
        save_to(&dir.file(), &tabs(10, false, THEM));
        assert!(!save_for(&dir.file(), ME, &them_alive, &tabs(1, true, ME)));
        assert!(!save_for(&dir.file(), ME, &nobody, &tabs(1, false, ME)));
        // Closing its last tab doesn't forget them either.
        clear_for(&dir.file(), ME);
        assert_eq!(start(&dir, NEXT, &nobody), 10);
        clear_for(&dir.file(), NEXT);
        assert_eq!(start(&dir, THEM, &nobody), 0);
    }

    #[test]
    fn a_third_window_does_not_replace_tabs_nobody_reopened() {
        let dir = Dir::new("third");
        save_to(&dir.file(), &tabs(10, false, THEM));
        dir.aged(TAKE_OVER_AFTER);
        assert!(save_for(&dir.file(), ME, &nobody, &tabs(2, false, ME)));
        dir.aged(TAKE_OVER_AFTER);
        assert!(!save_for(&dir.file(), NEXT, &nobody, &tabs(1, true, NEXT)));
        // The last one used is first. Nobody has come back for the others in a week:
        // they don't show up in a second window, and give up their place.
        assert_eq!(start(&dir, ME, &nobody), 2);
        dir.aged(KEPT_FOR);
        assert_eq!(start(&dir, NEXT, &me_alive), 0);
        assert!(save_for(&dir.file(), NEXT, &nobody, &tabs(1, true, NEXT)));
        assert_eq!(start(&dir, THEM, &nobody), 1);
    }

    #[test]
    fn reopens_the_only_tabs_there_are_however_old() {
        let dir = Dir::new("holiday");
        let [main, prev] = files(&dir.file());
        for file in [main, prev] {
            save_to(&file, &tabs(10, false, THEM));
            dir.aged(KEPT_FOR * 4);
            assert_eq!(start(&dir, ME, &nobody), 10);
            clear_for(&dir.file(), ME);
            assert!(!file.exists());
        }
    }

    #[test]
    fn a_file_that_cannot_be_read_is_left_alone() {
        // A directory is there but can't be read, on any system.
        for which in 0..2 {
            let dir = Dir::new("locked");
            let file = files(&dir.file())[which].clone();
            std::fs::create_dir(&file).unwrap();
            assert!(!save_for(&dir.file(), ME, &nobody, &tabs(1, true, ME)));
            assert!(file.is_dir());
            // One that's no session is no loss.
            std::fs::remove_dir(&file).unwrap();
            std::fs::write(&file, "{").unwrap();
            assert!(save_for(&dir.file(), ME, &nobody, &tabs(1, true, ME)));
        }
    }

    #[test]
    fn files_without_an_owner_go_by_age() {
        let dir = Dir::new("old");
        // What nterm 0.17 wrote.
        let old = r#"{"running":true,"active":0,"maximized":true,"width":1280.0,"height":800.0,"tabs":[{"zoomed":false,"focus":0,"tree":{"kind":"pane","profile":"Ubuntu"}}]}"#;
        std::fs::write(dir.file(), old).unwrap();
        assert!(load_from(&dir.file(), ME, &nobody).is_none());
        assert!(!save_for(&dir.file(), ME, &nobody, &session(true, Some(ME))));
        dir.aged(STALE_AFTER);
        assert!(load_from(&dir.file(), ME, &nobody).is_some_and(|s| s.maximized && s.tabs.len() == 1));
        // The same when the system wouldn't say when the owner started.
        save_to(&dir.file(), &session(true, Some(Owner { started: 0, ..THEM })));
        assert!(load_from(&dir.file(), ME, &nobody).is_none());
    }

    /// nterm 0.17's idea of the file, which has to keep reading what this one writes.
    #[test]
    fn older_versions_read_new_files() {
        #[derive(Deserialize)]
        struct OldSession {
            running: bool,
            tabs: Vec<OldTab>,
        }
        #[derive(Deserialize)]
        struct OldTab {
            tree: OldNode,
        }
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "lowercase")]
        enum OldNode {
            Pane { profile: String, claude: Option<String> },
        }
        let mut new = session(true, Some(ME));
        new.tabs[0].tree = SavedNode::Pane { profile: "Ubuntu".into(), cwd: None, claude: Some("abc".into()), distro: None, mode: None, tries: 2 };
        let old: OldSession = serde_json::from_str(&serde_json::to_string(&new).unwrap()).unwrap();
        let OldNode::Pane { profile, claude } = &old.tabs[0].tree;
        assert!(old.running);
        assert_eq!((profile.as_str(), claude.as_deref()), ("Ubuntu", Some("abc")));
    }

    #[test]
    fn minimizing_keeps_the_size_and_maximized() {
        let normal = Shape { width: 1280.0, height: 800.0, maximized: false };
        let resized = normal.remember(false, false, false, (1000.0, 700.0));
        assert_eq!(resized, Shape { width: 1000.0, height: 700.0, maximized: false });
        let maximized = resized.remember(false, true, false, (2560.0, 1400.0));
        assert_eq!(maximized, Shape { width: 1000.0, height: 700.0, maximized: true });
        // Windows: a minimized window is 160x28 and not maximized.
        assert_eq!(maximized.remember(true, false, false, (160.0, 28.0)), maximized);
        assert_eq!(resized.remember(true, false, false, (160.0, 28.0)), resized);
        // Whatever size it claims while minimized, it isn't how it was left.
        assert_eq!(maximized.remember(true, false, false, (500.0, 300.0)), maximized);
        // Not known to be minimized (Wayland), but no window is that small.
        assert_eq!(maximized.remember(false, false, false, (160.0, 28.0)), maximized);
        assert_eq!(maximized.remember(false, false, true, (2560.0, 1440.0)), maximized);
        // Restored to its normal size.
        assert_eq!(maximized.remember(false, false, false, (1000.0, 700.0)), resized);
        // The smallest window there is, rounded to whole pixels.
        assert_eq!(resized.remember(false, false, false, (419.7, 239.6)).width, 419.7);
    }

    #[test]
    fn repairs_a_saved_size_that_is_too_small() {
        let mut s = session(false, None);
        (s.width, s.height, s.maximized) = (160.0, 28.0, true);
        assert_eq!(s.shape((1280.0, 800.0)), Shape { width: 1280.0, height: 800.0, maximized: true });
        (s.width, s.height) = (900.0, 600.0);
        assert_eq!(s.shape((1280.0, 800.0)), Shape { width: 900.0, height: 600.0, maximized: true });
    }

    #[test]
    fn a_resume_that_never_works_is_given_up() {
        let t0 = Instant::now();
        let late = t0 + Duration::from_secs(90);
        let first = SavedNode::Pane { profile: "Ubuntu".into(), cwd: Some("/src".into()), claude: Some("abc-1".into()), distro: Some("Ubuntu".into()), mode: Some("plan".into()), tries: 0 };
        // Typed with `before` prompts shown, and saved with these signals.
        let round = |node: &SavedNode, before: u64, signals: &Signals, now: Instant| {
            let (mut r, command) = Resuming::from_saved(node).unwrap();
            assert_eq!(command, "claude --resume abc-1 --permission-mode plan");
            assert_eq!(&r.saved("Ubuntu".into(), signals, false, now), node, "not typed yet");
            r.typed = Some(Typed { at: t0, finished: 0, prompts: before });
            r.saved("Ubuntu".into(), signals, false, now)
        };
        // Closed before Claude had time to start, however often: still there. The same
        // while the shell shows that the command is still going.
        let unmarked = Signals::default();
        let marked = |prompts, command_started| Signals { prompts, command_started, ..Signals::default() };
        for (before, signals, now) in [
            (0, &unmarked, t0 + Duration::from_secs(20)),
            (1, &marked(1, Some(t0)), late),
            (2, &marked(2, None), late),
            // The shell was slow, and showed its first prompt after the typing.
            (0, &marked(1, None), late),
        ] {
            assert_eq!(round(&first, before, signals, now), first, "{signals:?}");
        }
        // Three starts that gave it a minute are enough, where the shell marks nothing,
        // or only its prompts (cmd.exe can't do more) and there's a new one.
        for (before, signals) in [(0, &unmarked), (1, &marked(2, None))] {
            let mut node = first.clone();
            for _ in 0..3 {
                node = round(&node, before, signals, late);
            }
            assert!(Resuming::from_saved(&node).is_none());
        }
    }

    #[test]
    fn a_shell_is_up_once_it_shows_a_prompt() {
        let up = |reported, at_prompt, ms| shell_is_up(reported, at_prompt, Duration::from_millis(ms));
        assert!(up(true, false, 0), "it said where it is");
        assert_eq!([0, 2499, 2500].map(|ms| up(false, true, ms)), [false, false, true]);
        // Nothing on the screen, or only messages: WSL boots, say. It isn't waited for forever.
        assert_eq!([2500, 14_999, 15_000].map(|ms| up(false, false, ms)), [false, false, true]);
    }

    #[test]
    fn resumes_go_one_at_a_time_the_active_tab_first() {
        let pane = |pane, active, ready| Waiting { pane, active, ready };
        let t0 = Instant::now();
        let after = |ms| t0 + Duration::from_millis(ms);
        let all = [pane(1, false, true), pane(2, false, true), pane(3, true, true)];
        assert_eq!(next_resume(&all, None, t0), Some(3));
        assert_eq!(next_resume(&all[..2], Some(t0), after(999)), None, "too soon");
        assert_eq!(next_resume(&all[..2], Some(t0), after(1000)), Some(1));
        // The active tab's shell is slow, or a tab in the background.
        assert_eq!(next_resume(&[pane(1, false, true), pane(3, true, false)], None, t0), None);
        assert_eq!(next_resume(&[pane(3, true, false), pane(4, true, true)], None, t0), Some(4));
        assert_eq!(next_resume(&[pane(1, false, false), pane(2, false, true)], None, t0), Some(2));
        assert_eq!(next_resume(&[], None, t0), None);
    }

    #[test]
    fn claudes_screen_is_the_one_the_resume_command_brings_up() {
        let node = SavedNode::Pane { profile: "Ubuntu".into(), cwd: Some("/src".into()), claude: Some("abc-1".into()), distro: None, mode: None, tries: 1 };
        let fresh = Resuming::from_saved(&node).unwrap().0;
        let typed = |alt| {
            let mut r = fresh.clone();
            r.typed_at(Typed { at: Instant::now(), finished: 0, prompts: 0 }, alt);
            r
        };
        let watch = |mut r: Resuming, screens: &[bool]| {
            screens.iter().for_each(|&alt| r.watch(alt));
            r.screen
        };
        assert_eq!(watch(typed(false), &[false, true, true]), Screen::Claude);
        // It left. What comes next is something else, vim say.
        assert_eq!(watch(typed(false), &[true, false, true]), Screen::Unknown);
        // Not before the command is typed, nor when something was there already.
        assert_eq!(watch(fresh.clone(), &[true]), Screen::Shell);
        assert_eq!(watch(typed(true), &[true]), Screen::Unknown);
        // You typed at the shell: the screen may come from that. Typing to Claude is
        // fine, also when nobody has looked at the pane since it came up.
        let mut r = typed(false);
        r.typed_after(false);
        assert_eq!(watch(r, &[true]), Screen::Unknown);
        let mut r = typed(false);
        r.typed_after(true);
        assert_eq!(watch(r, &[true]), Screen::Claude);
    }

    #[test]
    fn on_the_alternate_screen_a_resume_has_not_failed() {
        let node = SavedNode::Pane { profile: "Ubuntu".into(), cwd: Some("/src".into()), claude: Some("abc-1".into()), distro: None, mode: None, tries: 2 };
        let mut r = Resuming::from_saved(&node).unwrap().0;
        r.typed = Some(Typed { at: Instant::now(), finished: 0, prompts: 0 });
        let late = Instant::now() + Duration::from_secs(90);
        let saved = |alt| r.saved("Ubuntu".into(), &Signals::default(), alt, late);
        assert_eq!(saved(true), node);
        assert!(matches!(saved(false), SavedNode::Pane { tries: 3, .. }));
    }
}
