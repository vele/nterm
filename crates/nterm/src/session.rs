//! The window's tabs, splits and directories, saved so the next start can reopen them.
//!
//! The running nterm rewrites `session.json` (next to config.toml) every few seconds
//! and once more when the window closes. The file names the process that writes it, so
//! a second nterm started while the first is still running starts with a plain tab and
//! leaves the session alone, until the first one is gone; then it saves its own tabs.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::panes::Dir;

/// How often the running window saves.
pub const SAVE_EVERY: Duration = Duration::from_secs(5);
/// How old a `running` file has to be to count as left behind by a crash, when it
/// doesn't say which process it belongs to (nterm 0.17 and older).
const STALE_AFTER: Duration = Duration::from_secs(20);
/// How long a window that was already open leaves a crashed window's file alone: time
/// to start nterm again and get those tabs back.
const CRASH_GRACE: Duration = Duration::from_secs(60);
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
    /// When the resume command was typed, and how many commands had ended in the pane
    /// by then ([`nterm_term::Signals::finished`]).
    pub typed: Option<(Instant, u64)>,
}

impl Resuming {
    /// A resume that didn't work isn't tried for ever. Where the shell marks its
    /// prompts, [`Self::ended`] sees it fail; elsewhere this many starts are enough.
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
        let resuming = Self { claude: claude.clone(), cwd: cwd.clone(), distro: distro.clone(), mode: mode.clone(), tries: *tries, typed: None };
        Some((resuming, command))
    }

    /// The resume command ran and is over, with `finished` commands ended in the pane:
    /// Claude didn't start, or has been and gone.
    pub fn ended(&self, finished: u64) -> bool {
        self.typed.is_some_and(|(_, before)| finished > before)
    }

    /// The pane to save.
    pub fn saved(&self, profile: String, now: Instant) -> SavedNode {
        let waited = self.typed.is_some_and(|(at, _)| now.saturating_duration_since(at) >= Self::TRY_TAKES);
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

fn read(path: &Path) -> Option<Session> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).inspect_err(|e| log::warn!("ignoring {}: {e}", path.display())).ok()
}

/// How long ago `path` was written.
fn age(path: &Path) -> Option<Duration> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok())
}

/// The saved session to restore, unless another nterm window is using it. It belongs
/// to this window from here on.
pub fn load() -> Option<Session> {
    load_from(&path(), Owner::me(), &nterm_sysmon::started)
}

fn load_from(path: &Path, me: Owner, started: &dyn Fn(u32) -> Option<u64>) -> Option<Session> {
    let mut session = read(path)?;
    if holder(&session, age(path), me, started) == Holder::Other {
        log::info!("another nterm window owns the session; starting fresh");
        return None;
    }
    if session.tabs.is_empty() {
        return None;
    }
    // Say so right away: an nterm started in the next few seconds would restore the
    // same tabs, and resume the same Claude sessions.
    session.running = true;
    session.owner = Some(me);
    save_to(path, &session);
    Some(session)
}

/// Whether this window may write the session file: it's this window's, or its window
/// is gone.
pub fn may_save() -> bool {
    may_save_to(&path(), Owner::me(), &nterm_sysmon::started)
}

fn may_save_to(path: &Path, me: Owner, started: &dyn Fn(u32) -> Option<u64>) -> bool {
    let Some(session) = read(path) else { return true };
    let age = age(path);
    match holder(&session, age, me, started) {
        Holder::Free | Holder::Me => true,
        Holder::Other => false,
        Holder::Crashed => age.is_none_or(|a| a >= CRASH_GRACE),
    }
}

pub fn save(session: &Session) {
    save_to(&path(), session);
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

/// Forget the session (every tab was closed, so the next start is a fresh one).
pub fn clear() {
    let _ = std::fs::remove_file(path());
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
    let flag = match mode {
        Some("bypassPermissions") => " --dangerously-skip-permissions",
        Some("acceptEdits") => " --permission-mode acceptEdits",
        Some("plan") => " --permission-mode plan",
        Some("auto") => " --permission-mode auto",
        Some("dontAsk") => " --permission-mode dontAsk",
        _ => "",
    };
    Some(format!("claude --resume {id}{flag}"))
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

        /// Make the file look saved this long ago.
        fn aged(&self, ago: Duration) {
            std::fs::File::options().write(true).open(self.file()).unwrap().set_modified(SystemTime::now() - ago).unwrap();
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

    #[test]
    fn restarting_right_after_a_crash_restores_the_tabs() {
        let dir = Dir::new("crash");
        save_to(&dir.file(), &session(true, Some(THEM)));
        let got = load_from(&dir.file(), ME, &nobody).expect("the owner is dead");
        assert_eq!(got.tabs, session(true, None).tabs);
        // It's this window's now, and nobody else's.
        assert!(may_save_to(&dir.file(), ME, &nobody));
        assert!(load_from(&dir.file(), THEM, &|pid| (pid == ME.pid).then_some(ME.started)).is_none());
    }

    #[test]
    fn a_running_window_keeps_its_session() {
        let dir = Dir::new("live");
        save_to(&dir.file(), &session(true, Some(THEM)));
        // Even one that hasn't saved for a while: the computer slept, say.
        dir.aged(Duration::from_secs(3600));
        assert!(load_from(&dir.file(), ME, &them_alive).is_none());
        assert!(!may_save_to(&dir.file(), ME, &them_alive));
        // Another process with the same id, started later, isn't that window.
        let reused = |pid: u32| (pid == THEM.pid).then_some(THEM.started + 500);
        assert!(load_from(&dir.file(), ME, &reused).is_some());
    }

    #[test]
    fn a_second_window_takes_over_when_the_first_is_gone() {
        let dir = Dir::new("second");
        assert!(may_save_to(&dir.file(), ME, &nobody), "no file yet");
        save_to(&dir.file(), &session(true, Some(THEM)));
        assert!(!may_save_to(&dir.file(), ME, &them_alive));
        save_to(&dir.file(), &session(false, Some(THEM)));
        assert!(may_save_to(&dir.file(), ME, &them_alive), "closed, though its process hasn't quite exited");
        // After a crash it waits, so that starting nterm again gets those tabs back.
        save_to(&dir.file(), &session(true, Some(THEM)));
        assert!(!may_save_to(&dir.file(), ME, &nobody));
        dir.aged(CRASH_GRACE);
        assert!(may_save_to(&dir.file(), ME, &nobody));
    }

    #[test]
    fn files_without_an_owner_go_by_age() {
        let dir = Dir::new("old");
        // What nterm 0.17 wrote.
        let old = r#"{"running":true,"active":0,"maximized":true,"width":1280.0,"height":800.0,"tabs":[{"zoomed":false,"focus":0,"tree":{"kind":"pane","profile":"Ubuntu"}}]}"#;
        std::fs::write(dir.file(), old).unwrap();
        assert!(load_from(&dir.file(), ME, &nobody).is_none());
        assert!(!may_save_to(&dir.file(), ME, &nobody));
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
        let mut node = SavedNode::Pane { profile: "Ubuntu".into(), cwd: Some("/src".into()), claude: Some("abc-1".into()), distro: Some("Ubuntu".into()), mode: Some("plan".into()), tries: 0 };
        // Closed before Claude had time to start, however often: still there.
        for _ in 0..10 {
            let (mut r, command) = Resuming::from_saved(&node).unwrap();
            assert_eq!(command, "claude --resume abc-1 --permission-mode plan");
            assert_eq!(r.saved("Ubuntu".into(), t0), node, "not typed yet");
            r.typed = Some((t0, 0));
            assert_eq!(r.saved("Ubuntu".into(), t0 + Duration::from_secs(20)), node);
        }
        // Three starts that gave it a minute are enough.
        for _ in 0..3 {
            let (mut r, _) = Resuming::from_saved(&node).unwrap();
            r.typed = Some((t0, 0));
            node = r.saved("Ubuntu".into(), t0 + Duration::from_secs(90));
        }
        assert!(Resuming::from_saved(&node).is_none());
    }
}
