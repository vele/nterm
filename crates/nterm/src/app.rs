//! The window, its tabs, and routing of input and terminal events.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use alacritty_terminal::event::Event as TermEvent;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::Rgb;
use nterm_config::{Config, Profile, ProfileKind};
use nterm_render::{AgentsView, CLAUDE_COLOR, ClaudeMark, CommandsView, ContextMenuView, CursorView, HeaderView, Hit, HintView, INTRO_SECONDS, Layout, MenuView, PaneView, Palette, Rect, Renderer, Rgba, ScrollbarView, Segment, StatusView, TabView, TooltipView, Ui};
use nterm_git::{CheckState, GitWatcher, RepoStatus};
use nterm_sysmon::{Monitor, human_bytes};
use nterm_term::{GridSize, Pane, PaneId, Progress};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, Ime, KeyEvent, MouseButton, MouseScrollDelta, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{CursorIcon, Fullscreen, ResizeDirection, UserAttentionType, Window, WindowId};

use crate::input::{self, MouseButton as TermButton};
use crate::commands::{Action, Command};
use crate::copymode::{CopyMode, Motion};
use crate::quickselect::{Mode as QuickMode, Pick, QuickSelect};
use crate::sidepanel::{Do as SideDo, GitPanel, SidePanel, Tab as SideTab};
use crate::themebuilder::{Focus as TbFocus, Input as TbInput, ThemeBuilder};
use crate::links::{FileTarget, Link};
use crate::pace::{Cause, FrameCount, Moving, Pacer, animation_interval, background_output_shows};
use crate::panes::{Dir, Divider, Node, Toward};
use crate::search::SearchState;
use crate::session::{MIN_SIZE, RESUME_EVERY, Resuming, SavedNode, SavedTab, Screen, Session, Shape, Typed, Waiting, next_resume, shell_is_up};

/// What to open in the first tab, from the command line.
#[derive(Default, Debug)]
pub struct Launch {
    /// One tab per `--profile`; the last one is active.
    pub profiles: Vec<String>,
    /// Run this instead of the last tab's shell (inside the distro for WSL profiles).
    pub exec: Option<Vec<String>>,
    /// `--install-claude-hooks` (false) / `--uninstall-claude-hooks` (true): do that and exit.
    pub claude_hooks: Option<bool>,
    /// `--render-demo DIR`: render screenshots offscreen and exit.
    pub render_demo: Option<std::path::PathBuf>,
    /// `--test-notification`: show a desktop notification and exit.
    pub test_notification: bool,
}

impl Launch {
    pub fn from_args(mut args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut launch = Launch::default();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "-p" | "--profile" => launch.profiles.push(args.next().ok_or("--profile needs a name")?),
                "-e" | "--exec" => {
                    let rest: Vec<String> = args.by_ref().collect();
                    if rest.is_empty() {
                        return Err("--exec needs a command".into());
                    }
                    launch.exec = Some(rest);
                }
                "--render-demo" => launch.render_demo = Some(args.next().ok_or("--render-demo needs a directory")?.into()),
                "--install-claude-hooks" => launch.claude_hooks = Some(false),
                "--test-notification" => launch.test_notification = true,
                "--uninstall-claude-hooks" => launch.claude_hooks = Some(true),
                "-h" | "--help" => return Err(USAGE.into()),
                "-V" | "--version" => return Err(format!("nterm {}", env!("CARGO_PKG_VERSION"))),
                other => return Err(format!("unknown argument: {other}\n\n{USAGE}")),
            }
        }
        Ok(launch)
    }

    /// Started without saying what to open.
    fn is_plain(&self) -> bool {
        self.profiles.is_empty() && self.exec.is_none()
    }

    /// The profiles to open at startup, with `--exec` applied to the last.
    fn resolve(&self, config: &Config, profiles: &[Profile]) -> Vec<Profile> {
        let find = |name: &String| profiles.iter().position(|p| p.name.eq_ignore_ascii_case(name));
        let mut out: Vec<Profile> = self.profiles.iter().filter_map(find).map(|i| profiles[i].clone()).collect();
        if out.is_empty() {
            out.push(profiles[config.default_profile_index(profiles)].clone());
        }
        if let (Some(exec), Some(profile)) = (&self.exec, out.last_mut()) {
            if profile.kind == ProfileKind::Wsl {
                profile.args.push("--".into());
                profile.args.extend(exec.iter().cloned());
            } else {
                profile.command = exec[0].clone();
                profile.args = exec[1..].to_vec();
            }
        }
        out
    }
}

pub const USAGE: &str = "usage: nterm [-p|--profile NAME] [-e|--exec COMMAND [ARGS...]]

  -p, --profile NAME   open a tab with this profile (e.g. Ubuntu, PowerShell, cmd); repeatable
  -e, --exec CMD ...   run CMD in the last tab instead of its shell (inside the distro for WSL)
  --install-claude-hooks     let nterm show Claude Code's state (edits ~/.claude/settings.json
                             on Windows and in each WSL distro, after backing it up)
  --uninstall-claude-hooks   remove them again
  --render-demo DIR          render demo screenshots offscreen into DIR
  --test-notification        show a desktop notification, to check they work
";

const PANE_BUSY: &str = "The pane is busy: commands run at a shell prompt";
/// Where a restored pane waits for its turn to resume Claude.
const RESUMING: &str = "resuming Claude…";
/// You typed something before it was its turn.
const NOT_RESUMED: &str = "Claude isn't resumed, as you typed first: claude --resume brings it back";

pub const PALETTE_PLACEHOLDER: &str = "Type a command, a profile, or a tab…";

pub enum UserEvent {
    Term(PaneId, TermEvent),
    Sysmon,
    Git,
    HistoryResults(u64, Vec<nterm_term::history::HistoryHit>),
    ConfigTick,
    /// It's time to resume Claude in the next pane.
    ResumeNext,
    Toast(String),
    /// The global hotkey was pressed.
    #[cfg_attr(not(windows), allow(dead_code))]
    Hotkey,
    /// A notification about this pane was clicked.
    FocusPane(PaneId),
    /// The dialog that this pane's Claude session has open, if it can be answered from
    /// here, looked for as [`crate::answering::Answering::look`] said.
    Asked(PaneId, u64, Option<nterm_claude::answer::Ask>),
    /// The answer to this dialog should have been taken by now.
    AnswerOver(PaneId, std::path::PathBuf),
}

/// Lets the Win32 message hook (set before the event loop exists) reach the app.
pub static PROXY: std::sync::Mutex<Option<EventLoopProxy<UserEvent>>> = std::sync::Mutex::new(None);

/// One terminal in a tab.
struct Slot {
    pane: Pane,
    exit_code: Option<i32>,
    /// The cwd last handed to the git watcher.
    git_cwd: Option<String>,
    /// Claude Code running in this pane, from its hook events.
    claude: Option<nterm_claude::ClaudeSession>,
    /// The question it has open, for the side panel.
    answering: Option<crate::answering::Answering>,
    /// When that session finished a turn you haven't seen yet.
    unread: Option<SystemTime>,
    /// A command to type once the shell is up (resuming Claude after a restore).
    pending: Option<(String, Instant)>,
    /// The Claude session being resumed here after a restore, until it reports in.
    resuming: Option<Resuming>,
    /// `claude` is only what `resuming` says: Claude is on the screen, but hasn't
    /// reported in.
    provisional: bool,
    /// The directory a restored pane started in, for shells that don't report theirs.
    start_cwd: Option<String>,
    /// The last finished command already looked at (by prompt number), for notifications.
    seen_exit: u64,
    /// Every prompt in the scrollback for the scrollbar, and what it was computed from.
    prompt_marks: Option<(PromptKey, Vec<PromptMark>)>,
    /// Typing and pasting are ignored (Windows Terminal's read-only panes).
    read_only: bool,
    /// It only shows what one git command prints: it stays open when that is done,
    /// and isn't saved.
    viewer: bool,
}

/// Prompts, exits, scrollback size, and when: the scrollbar's marks are redone when these change.
type PromptKey = (u64, usize, usize, Instant);
/// Where a prompt is in the scrollback (0–1) and its command's exit code.
type PromptMark = (f32, Option<i32>);

impl Slot {
    fn new(pane: Pane) -> Self {
        Self { pane, exit_code: None, git_cwd: None, claude: None, answering: None, unread: None, pending: None, resuming: None, provisional: false, start_cwd: None, seen_exit: 0, prompt_marks: None, read_only: false, viewer: false }
    }

    /// Pick up a saved pane where it was: remember its directory, and queue resuming
    /// its Claude session.
    fn restore(&mut self, saved: &SavedNode, with_claude: bool) {
        let SavedNode::Pane { cwd, .. } = saved else { return };
        self.start_cwd = cwd.clone();
        if let Some((resuming, command)) = Resuming::from_saved(saved).filter(|_| with_claude) {
            self.pending = Some((format!("{command}\r"), Instant::now()));
            self.resuming = Some(resuming);
        }
    }

    /// The queued resume command waits for its turn.
    fn waits_to_resume(&self) -> bool {
        self.pending.is_some() && self.resuming.is_some() && !self.pane.exited
    }

    /// Whether the queued command can be typed. A shell that exited isn't going to be up.
    fn shell_is_up(&self) -> bool {
        let Some((_, queued)) = self.pending.as_ref().filter(|_| !self.pane.exited) else { return false };
        let reported = self.pane.signals.lock().cwd.is_some();
        shell_is_up(reported, self.pane.term.lock().grid().cursor.point.column.0 > 0, queued.elapsed())
    }

    fn on_alt_screen(&self) -> bool {
        self.pane.term.lock().mode().contains(TermMode::ALT_SCREEN)
    }

    /// Type the queued command once the shell is ready.
    fn send_pending(&mut self) {
        let now = Typed::now(&self.pane.signals.lock());
        if self.shell_is_up()
            && let Some((text, _)) = self.pending.take()
        {
            let alt = self.on_alt_screen();
            if let Some(r) = self.resuming.as_mut() {
                r.typed_at(now, alt);
            }
            self.pane.write(text.into_bytes());
        }
        // Back at the prompt without a word from Claude: resuming it failed.
        self.resuming.take_if(|r| r.ended(now.finished));
    }

    /// Write what you typed, pasted or picked. (What the terminal itself tells the
    /// program, such as mouse reports and answers, goes to the pane directly.) A resume
    /// command that still waits is dropped, or it would end up in the line you began and
    /// run it; the session stays saved. True if that happened.
    fn type_input(&mut self, bytes: Vec<u8>) -> bool {
        let dropped = self.waits_to_resume();
        if dropped {
            self.pending = None;
        }
        let alt = self.resuming.is_some() && self.on_alt_screen();
        if let Some(r) = self.resuming.as_mut() {
            r.typed_after(alt);
        }
        self.pane.write(bytes);
        dropped
    }

    /// Apply what Claude Code's hooks sent.
    fn sync_claude(&mut self, now: SystemTime) -> crate::claude::Transition {
        let (payloads, ended) = {
            let mut signals = self.pane.signals.lock();
            (std::mem::take(&mut signals.claude), signals.ended_since_claude)
        };
        if !payloads.is_empty() && std::mem::take(&mut self.provisional) {
            // Claude speaks for itself from here on.
            self.claude = None;
        }
        let t = crate::claude::apply_payloads(&mut self.claude, payloads, now);
        if !self.provisional {
            if crate::claude::left_to_the_shell(ended)
                && let Some(c) = self.claude.as_mut().filter(|c| c.status != nterm_claude::Status::Ended)
            {
                c.end(now);
            }
            if self.claude.as_ref().is_some_and(|c| c.session_id.is_some()) {
                self.resuming = None;
            }
        }
        self.list_resumed(now);
        crate::claude::expire(&mut self.claude, now);
        t
    }

    /// The resumed Claude came up or left without reporting in, and the list doesn't
    /// show that yet.
    fn resumed_news(&self) -> bool {
        self.resuming.as_ref().is_some_and(|r| r.screen_with(self.on_alt_screen()) != r.screen)
    }

    /// While the resumed Claude is on the screen and hasn't reported in, list the session
    /// that was saved.
    fn list_resumed(&mut self, now: SystemTime) {
        let alt = self.resuming.is_some() && self.on_alt_screen();
        if let Some(r) = self.resuming.as_mut() {
            r.watch(alt);
        }
        let shown = self.resuming.as_ref().filter(|r| r.screen == Screen::Claude);
        if let Some(r) = shown {
            if self.claude.is_none() {
                self.claude = Some(r.session(now));
                self.provisional = true;
            }
        } else if std::mem::take(&mut self.provisional) {
            self.claude = None;
        }
    }

    /// Whether it sits at a shell prompt, so a command can be typed there. A viewer
    /// has none: its pager would take the command for keys, some of which write files.
    fn ready(&self) -> bool {
        if self.read_only || self.viewer || self.pane.exited {
            return false;
        }
        let term = self.pane.term.lock();
        let signals = self.pane.signals.lock();
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return false;
        }
        if signals.prompts > 0 {
            // Not every shell says that a command has started: Claude may be on its way.
            let resumes = self.resuming.as_ref().is_some_and(|r| r.running(&signals));
            signals.at_prompt() && signals.command_started.is_none() && !resumes
        } else {
            // No shell integration: at least don't type into Claude Code.
            self.claude.as_ref().is_none_or(|c| c.status == nterm_claude::Status::Ended)
        }
    }

    /// Type `cmd` at the prompt and run it; false if there's no prompt to type it at.
    fn run(&mut self, cmd: &str) -> bool {
        let ready = self.ready();
        if ready {
            self.pane.scroll(Scroll::Bottom);
            self.type_input(format!("{cmd}\r").into_bytes());
        }
        ready
    }

    /// What closes it, for a viewer whose git is done: it may have printed little, and
    /// has no prompt.
    fn closing_hint(&self) -> Option<&'static str> {
        (self.viewer && self.pane.exited).then_some("press any key to close")
    }

    /// How to bring this pane back.
    fn saved(&self, with_claude: bool) -> SavedNode {
        if let Some(r) = self.resuming.as_ref().filter(|_| with_claude) {
            let alt = self.on_alt_screen();
            return r.saved(self.pane.profile.name.clone(), &self.pane.signals.lock(), alt, Instant::now());
        }
        let shell_cwd = self.pane.signals.lock().cwd.clone().or_else(|| self.start_cwd.clone());
        saved_pane(&self.pane.profile, shell_cwd, self.claude.as_ref().filter(|_| with_claude))
    }
}

/// A tab: one or more panes, split in a tree.
struct Tab {
    slots: Vec<Slot>,
    /// Index into `slots` of the pane with the keyboard.
    focus: usize,
    tree: Node,
    /// Show only the focused pane, full size.
    zoomed: bool,
    /// Output arrived while in the background, or news from one of its panes while
    /// you weren't looking at that pane.
    activity: bool,
    /// The progress its bar showed in the last frame.
    drawn_progress: Option<Progress>,
    /// A name you gave the tab, shown instead of the program's title.
    name: Option<String>,
    /// Typing goes to every pane.
    broadcast: bool,
    /// Index into [`TAB_COLORS`].
    color: Option<usize>,
}

fn is_modifier(key: &Key) -> bool {
    matches!(key, Key::Named(NamedKey::Shift | NamedKey::Control | NamedKey::Alt | NamedKey::AltGraph | NamedKey::Super))
}

/// Whether an event of `key` only says that the key that closed a pane is still down,
/// or let go.
fn still_held(closed_by: &mut Option<PhysicalKey>, key: PhysicalKey, pressed: bool, repeat: bool) -> bool {
    let same = *closed_by == Some(key);
    if same && !(pressed && repeat) {
        *closed_by = None;
    }
    same && (repeat || !pressed)
}

/// Which of `texts`, the badges at the right end of the status bar `r` from the
/// right, is at (x, y). Laid out as `paint_status` does.
fn right_badge_at(r: Rect, scale: f32, cell_w: f32, texts: &[String], x: f32, y: f32) -> Option<usize> {
    let gap = (18.0 * scale).round();
    let mut left = r.x + r.w - (12.0 * scale).round();
    r.contains(x, y).then_some(())?;
    texts.iter().position(|t| {
        left -= nterm_render::cells(t) as f32 * cell_w;
        let hit = x >= left - gap / 2.0;
        left -= gap;
        hit
    })
}

/// The status bar's theme segment.
fn theme_segment(name: &str) -> String {
    format!("◐ {}", if name.is_empty() { "nterm" } else { name })
}

/// Colors a tab can be given (right-click it).
const TAB_COLORS: [(&str, u32); 8] = [
    ("red", 0xe5534b),
    ("orange", 0xe8913a),
    ("yellow", 0xd9b44a),
    ("green", 0x57ab5a),
    ("teal", 0x39c5bb),
    ("blue", 0x539bf5),
    ("purple", 0xb083f0),
    ("pink", 0xe275ad),
];

fn hex_color(hex: u32) -> Rgba {
    [((hex >> 16) & 0xff) as f32 / 255.0, ((hex >> 8) & 0xff) as f32 / 255.0, (hex & 0xff) as f32 / 255.0, 1.0]
}

/// Tabs closed this session, newest last, for "Reopen closed tab".
const MAX_CLOSED: usize = 10;

impl Tab {
    fn new(slot: Slot) -> Self {
        let tree = Node::Leaf(slot.pane.id);
        Self { slots: vec![slot], focus: 0, tree, zoomed: false, activity: false, drawn_progress: None, name: None, broadcast: false, color: None }
    }

    /// How to bring this tab back.
    fn saved(&self, with_claude: bool) -> SavedTab {
        let mut tree = self.tree.clone();
        for viewer in self.slots.iter().filter(|s| s.viewer) {
            tree.remove(viewer.pane.id);
        }
        let mut order = Vec::new();
        leaf_ids(&tree, &mut order);
        SavedTab {
            name: self.name.clone(),
            zoomed: self.zoomed,
            focus: order.iter().position(|&id| id == self.pane().id).unwrap_or(0),
            color: self.color.map(|i| TAB_COLORS[i].0.to_string()),
            tree: saved_node(self, &tree, with_claude),
        }
    }

    /// Send typed input to the focused pane, or to every pane while broadcasting. True
    /// if Claude was about to be resumed in one, and now isn't ([`Slot::type_input`]).
    fn write_input(&mut self, bytes: Vec<u8>) -> bool {
        if !self.broadcast {
            return self.slots[self.focus].type_input(bytes);
        }
        let mut dropped = false;
        for s in self.slots.iter_mut().filter(|s| !s.pane.exited) {
            dropped |= s.type_input(bytes.clone());
        }
        dropped
    }

    /// Type `text` as a paste, wherever typing goes, and return what to say about it: that
    /// it's `done`, unless there's something you should know instead.
    fn paste(&mut self, text: &str, done: Option<String>) -> Option<String> {
        if self.slot().read_only {
            return Some("This pane is read-only (right-click to change)".into());
        }
        let mode = *self.pane().term.lock().mode();
        self.pane().scroll(Scroll::Bottom);
        if self.write_input(input::paste_bytes(text, mode)) { Some(NOT_RESUMED.into()) } else { done }
    }

    /// Tell the same panes that a key was let go, which types nothing.
    fn write_release(&self, bytes: Vec<u8>) {
        for (i, s) in self.slots.iter().enumerate() {
            if i == self.focus || (self.broadcast && !s.pane.exited) {
                s.pane.write(bytes.clone());
            }
        }
    }

    /// What to say of a pane that waits for its turn to resume Claude: the focused one,
    /// or another if there's no Claude in that.
    fn resume_note(&self) -> Option<String> {
        if self.slot().waits_to_resume() {
            return Some(RESUMING.into());
        }
        let other = self.slots.iter().position(Slot::waits_to_resume).filter(|_| self.slot().claude.is_none())?;
        Some(format!("{RESUMING} · pane {}", other + 1))
    }

    /// The tab's text in the title bar.
    fn label(&self) -> &str {
        if self.name.is_none() && self.slot().waits_to_resume() { RESUMING } else { self.title() }
    }

    fn slot(&self) -> &Slot {
        &self.slots[self.focus]
    }

    fn pane(&self) -> &Pane {
        &self.slots[self.focus].pane
    }

    fn title(&self) -> &str {
        self.name.as_deref().unwrap_or_else(|| self.pane().display_title())
    }

    /// Put `slot` where the tab's viewer is, with the keyboard: returns the old pane,
    /// or `slot` if there's no viewer yet.
    fn replace_viewer(&mut self, slot: Slot) -> Result<PaneId, Box<Slot>> {
        let Some(i) = self.slots.iter().position(|s| s.viewer) else { return Err(Box::new(slot)) };
        let old = self.slots[i].pane.id;
        self.tree.split(old, slot.pane.id, Dir::Down);
        self.tree.remove(old);
        self.slots[i] = slot;
        self.focus = i;
        self.zoomed = false;
        Ok(old)
    }

    fn index_of(&self, id: PaneId) -> Option<usize> {
        self.slots.iter().position(|s| s.pane.id == id)
    }

    /// The Claude session the tab shows: the focused pane's, else one waiting for you, else any.
    fn claude(&self) -> Option<&nterm_claude::ClaudeSession> {
        if let Some(c) = self.slot().claude.as_ref() {
            return Some(c);
        }
        let all: Vec<_> = self.slots.iter().filter_map(|s| s.claude.as_ref()).collect();
        all.iter().find(|c| c.status == nterm_claude::Status::WaitingForInput).or(all.first()).copied()
    }

    fn claude_mark(&self) -> Option<ClaudeMark> {
        let panes: Vec<_> = self.slots.iter().enumerate().filter_map(|(i, s)| Some((s.claude.as_ref()?, i == self.focus, s.unread.is_some()))).collect();
        crate::claude::tab_mark(&panes)
    }
}

/// Type queued commands in the panes whose shell is ready, but resume Claude only in one
/// of them, and not right after the `last`. True if it was.
fn send_queued(tabs: &mut [Tab], active: usize, last: &mut Option<Instant>, now: Instant) -> bool {
    let panes = tabs.iter().enumerate().flat_map(|(i, t)| t.slots.iter().map(move |s| (i, s)));
    let waiting: Vec<Waiting> = panes.filter(|(_, s)| s.waits_to_resume()).map(|(i, s)| Waiting { pane: s.pane.id, active: i == active, ready: s.shell_is_up() }).collect();
    let next = next_resume(&waiting, *last, now);
    for slot in tabs.iter_mut().flat_map(|t| &mut t.slots) {
        if !slot.waits_to_resume() || Some(slot.pane.id) == next {
            slot.send_pending();
        }
    }
    if next.is_some() {
        *last = Some(now);
    }
    next.is_some()
}

/// Where a pane is drawn: its slot, and its whole-cell grid.
#[derive(Debug, Clone, Copy)]
struct PaneGeom {
    slot: usize,
    /// The space it was given (larger than `grid`, which snaps to whole cells).
    area: Rect,
    grid: Rect,
    cols: usize,
    lines: usize,
}

fn pane_gap(layout: &Layout) -> f32 {
    crate::panes::gap(layout.cell_w)
}

fn tab_geometry(layout: &Layout, tab: &Tab) -> (Vec<PaneGeom>, Vec<Divider>) {
    let geom = |slot, area: Rect| {
        let (grid, cols, lines) = layout.fit(crate::panes::padded(area, layout.content, layout.cell_w));
        PaneGeom { slot, area, grid, cols, lines }
    };
    if tab.zoomed || tab.slots.len() == 1 {
        return (vec![geom(tab.focus, layout.content)], Vec::new());
    }
    let (rects, dividers) = tab.tree.layout(layout.content, pane_gap(layout));
    let panes = rects.into_iter().filter_map(|(id, r)| Some(geom(tab.index_of(id)?, r))).collect();
    (panes, dividers)
}

/// A tab's pane ids, left to right (the order slots are restored in).
fn leaf_ids(node: &Node, out: &mut Vec<PaneId>) {
    match node {
        Node::Leaf(id) => out.push(*id),
        Node::Split { a, b, .. } => {
            leaf_ids(a, out);
            leaf_ids(b, out);
        }
    }
}

/// What to save of a pane: its shell, and the Claude session to resume in it.
fn saved_pane(profile: &Profile, shell_cwd: Option<String>, claude: Option<&nterm_claude::ClaudeSession>) -> SavedNode {
    // Claude resumes per project, so its directory wins over the shell's.
    let claude = claude.filter(|c| c.status != nterm_claude::Status::Ended);
    let cwd = claude.and_then(|c| c.cwd.clone()).or(shell_cwd);
    let distro = claude.and_then(|c| c.wsl_distro.clone()).filter(|_| profile.kind != ProfileKind::Wsl);
    let mode = claude.and_then(|c| if c.skip_permissions { Some("bypassPermissions".into()) } else { c.permission_mode.clone() });
    SavedNode::Pane { profile: profile.name.clone(), cwd, claude: claude.and_then(|c| c.session_id.clone()), distro, mode, tries: 0 }
}

fn saved_node(tab: &Tab, node: &Node, with_claude: bool) -> SavedNode {
    match node {
        Node::Leaf(id) => {
            let Some(slot) = tab.index_of(*id).map(|i| &tab.slots[i]) else {
                return SavedNode::Pane { profile: tab.pane().profile.name.clone(), cwd: None, claude: None, distro: None, mode: None, tries: 0 };
            };
            slot.saved(with_claude)
        }
        Node::Split { dir, ratio, a, b } => SavedNode::Split {
            dir: (*dir).into(),
            ratio: *ratio,
            a: Box::new(saved_node(tab, a, with_claude)),
            b: Box::new(saved_node(tab, b, with_claude)),
        },
    }
}

/// Which profile reopens a saved pane. Normally the one it was, but a Windows shell
/// (PowerShell, cmd) that saved a Linux path had `wsl` running inside it: reopening
/// PowerShell couldn't go there, nor run that Claude session, so it reopens as WSL
/// (the distro Claude ran in, else the usual WSL profile).
fn restore_profile(profiles: &[Profile], saved: &str, cwd: Option<&str>, distro: Option<&str>, fallback: usize, wsl: usize) -> usize {
    let i = profiles.iter().position(|p| p.name == saved).unwrap_or(fallback);
    let windows_shell = profiles.get(i).is_some_and(|p| matches!(p.kind, ProfileKind::PowerShell | ProfileKind::Cmd));
    if !(windows_shell && cwd.is_some_and(|c| c.starts_with('/'))) {
        return i;
    }
    distro
        .and_then(|d| profiles.iter().position(|p| wsl_distro(p).is_some_and(|w| w.eq_ignore_ascii_case(d))))
        .or_else(|| profiles.get(wsl).filter(|p| p.kind == ProfileKind::Wsl).map(|_| wsl))
        .unwrap_or(i)
}

/// Flash the taskbar button, only while the window isn't focused: Windows stops
/// the flash when the window gains focus, so a flash started while it's already
/// focused would stay lit until you leave and come back. Inside the window, the tab's
/// activity dot does that job.
fn flash(state: &WindowState, config: &Config) {
    if !state.focused && config.notifications.flash_taskbar {
        state.window.request_user_attention(Some(UserAttentionType::Informational));
    }
}

impl WindowState {
    /// You're typing or clicking in the active tab: its activity dot has done its job.
    fn mark_seen(&mut self) {
        if self.tabs.get_mut(self.active).is_some_and(|tab| std::mem::take(&mut tab.activity)) {
            self.window.request_redraw();
        }
    }
}

/// How to pass on news from a pane: a finished command, or a notification a program
/// asked for.
#[derive(Debug, PartialEq, Eq)]
struct Route {
    /// A toast inside nterm. Otherwise the window isn't in use, and the settings say
    /// whether to flash the taskbar or show a desktop notification (neither, unless
    /// turned on).
    toast: bool,
    /// Mark the tab, so the news leaves a trace either way.
    dot: bool,
}

fn route(focused: bool, active_tab: bool, focused_pane: bool) -> Route {
    Route { toast: focused, dot: !(focused && active_tab && focused_pane) }
}

/// The toast for a notification a program asked for; it names the tab unless you're
/// looking at it.
fn asked_toast(title: &str, body: &str, tab: &str, watching: bool) -> String {
    let text = match (title, body) {
        ("", body) if watching => format!("{tab}: {body}"),
        ("", text) | (text, "") => text.to_string(),
        (title, body) => format!("{title}: {body}"),
    };
    if watching { text } else { format!("{text} · {tab}") }
}

/// Start `profile` in `cwd` (a path as the shell reported it).
fn start_in(profile: &mut Profile, cwd: &str) {
    if profile.kind == ProfileKind::Wsl {
        if !cwd.starts_with('/') {
            return;
        }
        if let Some(i) = profile.args.iter().position(|a| a == "--cd") {
            if let Some(v) = profile.args.get_mut(i + 1) {
                *v = cwd.to_string();
            }
        } else {
            let at = profile.args.iter().position(|a| a == "--" || a == "-e" || a == "--exec").unwrap_or(profile.args.len());
            profile.args.splice(at..at, ["--cd".to_string(), cwd.to_string()]);
        }
    } else if std::path::Path::new(cwd).is_dir() {
        profile.cwd = Some(cwd.into());
    }
}

/// A file path as printed and the directory it was printed in.
type FileKey = (String, Option<String>);

struct Menu {
    selected: usize,
}

#[derive(Default)]
struct PaletteState {
    query: String,
    selected: usize,
    /// Asking for some text instead of a command.
    prompt: Option<Prompt>,
    /// The text waiting on a paste confirmation.
    paste: Option<String>,
    /// Commands typed earlier (for Recent commands): command, where.
    recent: Vec<(String, String)>,
    /// What to commit with: `git`, or `git -C <folder>` for a picked repository.
    git: String,
}

impl PaletteState {
    /// What to match commands against: the typed text, except in a prompt, whose
    /// entries are built from that text (an API id or token wouldn't match "Use this…").
    fn filter(&self) -> &str {
        if self.prompt.is_some() { "" } else { &self.query }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prompt {
    /// The active tab's new name.
    Rename,
    /// The task for a new Claude agent.
    Agent,
    /// Confirm pasting several lines into a shell that would run each one.
    Paste,
    /// Pick a command typed earlier.
    Recent,
    /// Pick the active tab's color.
    TabColor,
    /// A commit message, from the git panel.
    Commit,
    /// A Vault token (shown as dots).
    VaultToken,
    /// The variable to put a secret in.
    EnvName,
}

/// A right-click menu: label, shortcut hint, and what picking it does (None = disabled).
struct ContextMenu {
    x: f32,
    y: f32,
    items: Vec<(String, String, Option<Action>)>,
    selected: Option<usize>,
}

struct WindowState {
    window: Arc<Window>,
    renderer: Renderer,
    tabs: Vec<Tab>,
    active: usize,
    modifiers: ModifiersState,
    mouse: PhysicalPosition<f64>,
    selecting: bool,
    /// A split divider being dragged.
    drag: Option<Divider>,
    /// For double/triple-click detection.
    last_click: Option<(Instant, Point, u8)>,
    hover: Option<Hit>,
    cursor_icon: CursorIcon,
    last_title_click: Option<Instant>,
    /// The last click on a tab (for double-click to rename).
    last_tab_click: Option<(Instant, usize)>,
    /// A tab being dragged to a new place.
    tab_drag: Option<usize>,
    /// The theme drawn while the palette's selection is on it.
    theme_preview: Option<String>,
    /// When the mouse came to rest on the current link (for its preview).
    link_since: Instant,
    /// The last file path looked up on disk: (path, cwd) and what was found.
    file_cache: Option<(FileKey, Option<FileTarget>)>,
    context: Option<ContextMenu>,
    menu: Option<Menu>,
    search: Option<SearchState>,
    /// The Claude agents panel, with its selected row.
    agents: Option<usize>,
    /// The command palette.
    commands: Option<PaletteState>,
    /// The link under the mouse while Ctrl is held.
    link: Option<Link>,
    /// When the startup intro began, while it plays.
    intro: Option<Instant>,
    toast: Option<(String, Instant)>,
    /// Where the cursor is drawn while it glides, in (column, line) cells.
    cursor_anim: Option<(f32, f32)>,
    /// Blinking restarts from here (on key presses) and stops a while after.
    blink_epoch: Instant,
    /// When to draw next.
    pace: Pacer,
    /// Frames drawn and what for, for the log.
    frames: FrameCount,
    /// Frames in a row Windows wouldn't show, to back off retrying.
    skipped_frames: u32,
    focused: bool,
    clipboard: Option<arboard::Clipboard>,
    /// Quick select labels on the focused pane.
    quick: Option<QuickSelect>,
    copy_mode: Option<CopyMode>,
    /// When a pane was last scrolled (the scrollbar shows for a moment after).
    scrolled_at: Option<Instant>,
    /// A scrollbar being dragged: the pane's slot.
    scroll_drag: Option<usize>,
    /// When Claude was last resumed in a restored pane.
    resumed_at: Option<Instant>,
    /// Tabs closed this session: where they were, and how to bring them back.
    closed: Vec<(usize, SavedTab)>,
    /// The key that closed a pane, while it's down: the pane that gets the keyboard
    /// next isn't what it was meant for.
    closed_by: Option<PhysicalKey>,
    /// The last bell, for the visual flash.
    bell: Option<(PaneId, Instant)>,
    /// The last key combination, for the status bar.
    pressed: Option<crate::chord::Pressed>,
    theme_builder: Option<ThemeBuilder>,
    /// The docked side panel, when open.
    side: Option<SidePanel>,
    /// Esc was pressed once with unsaved theme changes.
    theme_discard_warned: bool,
}

pub struct App {
    proxy: EventLoopProxy<UserEvent>,
    launch: Launch,
    config: Config,
    config_mtime: Option<SystemTime>,
    profiles: Vec<Profile>,
    state: Option<WindowState>,
    monitor: Monitor,
    git: GitWatcher,
    /// GitHub link previews.
    unfurl: nterm_git::Unfurler,
    next_pane: PaneId,
    start: Instant,
    /// Seconds since the session was last saved.
    session_tick: u32,
    /// The window's size when last not maximized, to restore it unmaximized, and
    /// whether it's maximized.
    shape: Shape,
    /// The global hotkey currently registered.
    hotkey: String,
    /// Claude plan usage, polled in the background.
    usage: crate::usage::UsageWatcher,
    /// Where the Claude Code hooks were updated from the side panel, and when.
    hooks_updated: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<crate::claude::HookPlace, SystemTime>>>,
    a32: crate::a32::A32Watcher,
    /// A Stop or Restart that needs a second click: (instance id, verb, when).
    a32_confirm: Option<(String, &'static str, Instant)>,
    secrets: crate::vault::SecretsWatcher,
    /// The secret waiting on a variable name.
    secret_env: Option<crate::vault::Which>,
    /// Secret values to hide wherever they show on screen.
    masked: Vec<String>,
    actions: nterm_git::actions::ActionsWatcher,
    runners: nterm_git::runners::RunnersWatcher,
    /// Runner hosts showing their idle and offline runners too.
    runner_hosts_open: std::collections::HashSet<String>,
    /// The git panel's data for the focused pane's repository.
    git_panel: std::sync::Arc<std::sync::Mutex<GitPanel>>,
}

impl App {
    pub fn new(proxy: EventLoopProxy<UserEvent>, launch: Launch) -> Self {
        let config = Config::load().unwrap_or_else(|e| {
            log::error!("config error, using defaults: {e:#}");
            Config::default()
        });
        let shape = Shape { width: config.window.width as f64, height: config.window.height as f64, maximized: false };
        let profiles = config.all_profiles();
        let days = config.history.days;
        std::thread::spawn(move || nterm_term::history::prune(days));
        log::info!("profiles: {:?}", profiles.iter().map(|p| &p.name).collect::<Vec<_>>());

        let sys_proxy = proxy.clone();
        let monitor = Monitor::start(Duration::from_millis(config.status_bar.refresh_ms), move || {
            let _ = sys_proxy.send_event(UserEvent::Sysmon);
        });

        let git_proxy = proxy.clone();
        let git = GitWatcher::new(move || {
            let _ = git_proxy.send_event(UserEvent::Git);
        });

        let unfurl_proxy = proxy.clone();
        let unfurl = nterm_git::Unfurler::new(move || {
            let _ = unfurl_proxy.send_event(UserEvent::Git);
        });

        let usage_proxy = proxy.clone();
        let distros: Vec<String> = profiles.iter().filter_map(wsl_distro).collect();
        let usage = crate::usage::UsageWatcher::start(distros, move || {
            let _ = usage_proxy.send_event(UserEvent::Git);
        });

        let a32_proxy = proxy.clone();
        let a32 = crate::a32::A32Watcher::new(profiles.iter().filter_map(wsl_distro).collect(), config.panels.a32_url.clone(), move || {
            let _ = a32_proxy.send_event(UserEvent::Git);
        });

        let secrets_proxy = proxy.clone();
        let secrets = crate::vault::SecretsWatcher::new(config.panels.vault_addr.clone(), move || {
            let _ = secrets_proxy.send_event(UserEvent::Git);
        });

        let actions_proxy = proxy.clone();
        let actions = nterm_git::actions::ActionsWatcher::new(move || {
            let _ = actions_proxy.send_event(UserEvent::Git);
        });

        let runners_proxy = std::sync::Mutex::new(proxy.clone());
        let today: nterm_git::runners::Today = Box::new(|| {
            let now = chrono::Local::now();
            let midnight = now.date_naive().and_hms_opt(0, 0, 0).and_then(|t| t.and_local_timezone(chrono::Local).earliest()).map_or_else(SystemTime::now, SystemTime::from);
            (now.format("%Y-%m-%d").to_string(), midnight)
        });
        let runners = nterm_git::runners::RunnersWatcher::new(Some(Config::path().with_file_name("runners-today.json")), today, move || {
            if let Ok(p) = runners_proxy.lock() {
                let _ = p.send_event(UserEvent::Git);
            }
        });

        // Poll the config file for changes once a second.
        let tick = proxy.clone();
        std::thread::Builder::new()
            .name("nterm-config-watch".into())
            .spawn(move || {
                while tick.send_event(UserEvent::ConfigTick).is_ok() {
                    std::thread::sleep(Duration::from_secs(1));
                }
            })
            .ok();

        Self {
            proxy,
            launch,
            config_mtime: Config::modified(),
            config,
            profiles,
            state: None,
            monitor,
            git,
            unfurl,
            next_pane: 1,
            start: Instant::now(),
            session_tick: 0,
            shape,
            hotkey: String::new(),
            usage,
            hooks_updated: Default::default(),
            actions,
            runners,
            runner_hosts_open: std::collections::HashSet::new(),
            a32,
            a32_confirm: None,
            secrets,
            secret_env: None,
            masked: Vec::new(),
            git_panel: Default::default(),
        }
    }

    fn grid_size(state: &WindowState) -> GridSize {
        let l = state.renderer.layout();
        GridSize { cols: l.cols, lines: l.lines, cell_width: l.cell_w as u16, cell_height: l.cell_h as u16 }
    }

    fn open_tab(&mut self, profile_index: usize) {
        if let Some(profile) = self.profiles.get(profile_index).cloned() {
            self.open_profile(profile);
        }
    }

    /// Start a shell for a new pane.
    fn spawn(&mut self, profile: &Profile) -> Option<Slot> {
        let state = self.state.as_ref()?;
        let id = self.next_pane;
        self.next_pane += 1;
        let proxy = self.proxy.clone();
        let sink = Arc::new(move |id, ev| {
            let _ = proxy.send_event(UserEvent::Term(id, ev));
        });
        let profile = crate::answering::profile_for(profile, self.config.claude.answer_questions);
        match Pane::spawn(id, &profile, Self::grid_size(state), self.config.scrollback, self.config.history.enabled, sink) {
            Ok(pane) => Some(Slot::new(pane)),
            Err(e) => {
                log::error!("could not start {}: {e:#}", profile.name);
                None
            }
        }
    }

    fn open_profile(&mut self, profile: Profile) {
        let Some(slot) = self.spawn(&profile) else { return };
        let Some(state) = self.state.as_mut() else { return };
        state.tabs.push(Tab::new(slot));
        state.active = state.tabs.len() - 1;
        self.after_tabs_changed();
    }

    fn close_tab(&mut self, event_loop: &ActiveEventLoop, index: usize) {
        let Some(state) = self.state.as_mut() else { return };
        if index >= state.tabs.len() {
            return;
        }
        if state.tabs.len() > 1 {
            let saved = state.tabs[index].saved(self.config.window.restore_claude);
            if state.closed.len() >= MAX_CLOSED {
                state.closed.remove(0);
            }
            state.closed.push((index, saved));
        }
        let removed = state.tabs.remove(index);
        for slot in &removed.slots {
            self.git.remove(slot.pane.id);
        }
        if state.tabs.is_empty() {
            // Everything was closed on purpose: next time starts fresh.
            if self.saves_session() {
                crate::session::clear();
            }
            event_loop.exit();
            return;
        }
        if state.active >= index && state.active > 0 {
            state.active -= 1;
        }
        self.after_tabs_changed();
    }

    /// Split the focused pane, starting the same shell in the same directory.
    /// With no direction, split along the longer side.
    fn split_pane(&mut self, dir: Option<Dir>) {
        let Some(state) = self.state.as_ref() else { return };
        let Some(tab) = state.tabs.get(state.active) else { return };
        let pane = tab.pane();
        // The profile as configured (not with --exec applied), in the pane's directory.
        let mut profile = self.profiles.iter().find(|p| p.name == pane.profile.name).cloned().unwrap_or_else(|| pane.profile.clone());
        let cwd = pane.signals.lock().cwd.clone();
        if let Some(cwd) = cwd {
            start_in(&mut profile, &cwd);
        }
        let Some(slot) = self.spawn(&profile) else { return };
        self.put_beside(slot, dir);
    }

    /// Add a pane next to the focused one, on the roomier side unless `dir` says, and
    /// give it the keyboard.
    fn put_beside(&mut self, slot: Slot, dir: Option<Dir>) {
        let Some(state) = self.state.as_mut() else { return };
        let layout = state.renderer.layout();
        let Some(tab) = state.tabs.get_mut(state.active) else { return };
        let (geoms, _) = tab_geometry(&layout, tab);
        let area = geoms.iter().find(|g| g.slot == tab.focus).map_or(layout.content, |g| g.area);
        let dir = dir.unwrap_or(if area.w >= area.h { Dir::Right } else { Dir::Down });
        tab.tree.split(tab.pane().id, slot.pane.id, dir);
        tab.slots.push(slot);
        tab.focus = tab.slots.len() - 1;
        tab.zoomed = false;
        self.relayout();
        self.after_tabs_changed();
    }

    /// Show what `git <args>` says in `dir`, in a pane beside the focused one that
    /// runs nothing else. The next one takes its place.
    fn view_git(&mut self, dir: &str, args: &[String]) {
        let target = self.git_target();
        let distro = self.git_panel.lock().ok().and_then(|g| g.target.as_ref()?.1.clone());
        let Some(tab) = self.state.as_ref().and_then(|s| s.tabs.get(s.active)) else { return };
        let title = crate::sidepanel::view_title(args);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (command, args) = nterm_git::cli::command(dir, distro.as_deref(), &args);
        let shell = &tab.pane().profile;
        let kind = if command == "wsl.exe" { ProfileKind::Wsl } else { shell.kind };
        let profile = Profile { command, args, cwd: None, kind, ..shell.clone() };
        let Some(mut slot) = self.spawn(&profile) else { return self.toast("Couldn't start git") };
        slot.viewer = true;
        slot.pane.title = Some(title);
        // It's about the same place, so the git panel goes on showing that.
        slot.pane.signals.lock().cwd = target.map(|(cwd, _)| cwd);
        let Some(state) = self.state.as_mut() else { return };
        let Some(tab) = state.tabs.get_mut(state.active) else { return };
        // A key meant for the pager mustn't reach the other panes.
        tab.broadcast = false;
        match tab.replace_viewer(slot) {
            Ok(old) => {
                self.git.remove(old);
                self.relayout();
                self.after_tabs_changed();
            }
            Err(slot) => self.put_beside(*slot, None),
        }
    }

    /// Close one pane; the last pane closes the tab.
    fn close_pane(&mut self, event_loop: &ActiveEventLoop, tab_index: usize, slot: usize) {
        let Some(state) = self.state.as_mut() else { return };
        let Some(tab) = state.tabs.get_mut(tab_index) else { return };
        if tab.slots.len() <= 1 {
            self.close_tab(event_loop, tab_index);
            return;
        }
        let Some(id) = tab.slots.get(slot).map(|s| s.pane.id) else { return };
        let focused_id = tab.pane().id;
        let next = tab.tree.remove(id);
        tab.slots.remove(slot);
        tab.zoomed = false;
        // Closing the focused pane gives focus to the one that took its space.
        let keep = if focused_id == id { next } else { Some(focused_id) };
        tab.focus = keep.and_then(|id| tab.index_of(id)).unwrap_or(0);
        self.git.remove(id);
        self.relayout();
        self.after_tabs_changed();
    }

    /// Give the keyboard to another pane in the active tab.
    fn focus_slot(&mut self, slot: usize) {
        let Some(state) = self.state.as_mut() else { return };
        let Some(tab) = state.tabs.get_mut(state.active) else { return };
        if slot == tab.focus || slot >= tab.slots.len() {
            return;
        }
        // Focus reporting (CSI I / CSI O) for apps that ask for it.
        for (i, report) in [(tab.focus, &b"\x1b[O"[..]), (slot, &b"\x1b[I"[..])] {
            let pane = &tab.slots[i].pane;
            let wants = pane.term.lock().mode().contains(TermMode::FOCUS_IN_OUT);
            if wants {
                pane.write(report);
            }
        }
        tab.focus = slot;
        let zoomed = tab.zoomed;
        state.selecting = false;
        state.link = None;
        if zoomed {
            self.relayout();
        }
        self.after_tabs_changed();
    }

    fn move_focus(&mut self, toward: Toward) {
        let Some(state) = self.state.as_ref() else { return };
        let Some(tab) = state.tabs.get(state.active) else { return };
        let layout = state.renderer.layout();
        let (rects, _) = tab.tree.layout(layout.content, pane_gap(&layout));
        if let Some(slot) = crate::panes::neighbor(&rects, tab.pane().id, toward).and_then(|id| tab.index_of(id)) {
            self.focus_slot(slot);
        }
    }

    /// Trade places with the next pane (reading order); the keyboard stays with
    /// the pane that moved.
    fn swap_panes(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let Some(tab) = state.tabs.get_mut(state.active) else { return };
        let order = tab.tree.leaves();
        if order.len() < 2 {
            self.toast("Only one pane: Ctrl+Shift+D or Ctrl+Shift+E splits it");
            return;
        }
        let id = tab.pane().id;
        let i = order.iter().position(|&p| p == id).unwrap_or(0);
        tab.tree.swap(id, order[(i + 1) % order.len()]);
        self.relayout();
    }

    fn resize_pane(&mut self, toward: Toward) {
        let Some(state) = self.state.as_mut() else { return };
        let Some(tab) = state.tabs.get_mut(state.active) else { return };
        let id = tab.pane().id;
        if !tab.zoomed && tab.tree.resize(id, toward, 0.05) {
            self.relayout();
        }
    }

    fn toggle_zoom(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let Some(tab) = state.tabs.get_mut(state.active) else { return };
        if tab.slots.len() > 1 {
            tab.zoomed = !tab.zoomed;
            let zoomed = tab.zoomed;
            self.relayout();
            if zoomed {
                self.toast("Pane zoomed: Ctrl+Shift+Enter to restore");
            }
        }
    }

    fn select_tab(&mut self, index: usize) {
        let Some(state) = self.state.as_mut() else { return };
        if index < state.tabs.len() {
            state.active = index;
            self.after_tabs_changed();
        }
    }

    /// The window as it is now, for the next start.
    fn snapshot(&mut self, running: bool) -> Option<Session> {
        let state = self.state.as_ref()?;
        let window = &state.window;
        let size = window.inner_size().to_logical::<f64>(window.scale_factor());
        self.shape = self.shape.remember(window.is_minimized() == Some(true), window.is_maximized(), window.fullscreen().is_some(), (size.width, size.height));
        let Shape { width, height, maximized } = self.shape;
        let with_claude = self.config.window.restore_claude;
        let tabs = state.tabs.iter().map(|tab| tab.saved(with_claude)).collect();
        Some(Session { running, owner: Some(crate::session::Owner::me()), active: state.active, maximized, width, height, tabs })
    }

    /// Whether this window's tabs are worth coming back to: not when it was started
    /// for one thing (`-p`, `-e`), which mustn't replace the tabs saved before it.
    fn saves_session(&self) -> bool {
        self.config.window.restore_session && self.launch.is_plain()
    }

    fn save_session(&mut self, running: bool) {
        if !self.saves_session() {
            return;
        }
        if let Some(session) = self.snapshot(running) {
            crate::session::save(&session);
        }
    }

    /// Reopen a saved window's tabs.
    fn restore_session(&mut self, session: Session) {
        for saved in session.tabs {
            if let Some(tab) = self.restore_tab(saved)
                && let Some(state) = self.state.as_mut() {
                    state.tabs.push(tab);
                }
        }
        let Some(state) = self.state.as_mut() else { return };
        if state.tabs.is_empty() {
            return;
        }
        state.active = session.active.min(state.tabs.len() - 1);
        log::info!("restored {} tab(s)", state.tabs.len());
        self.relayout();
        self.after_tabs_changed();
    }

    /// Start a saved tab's panes.
    fn restore_tab(&mut self, saved: SavedTab) -> Option<Tab> {
        let mut slots = Vec::new();
        let tree = self.restore_node(&saved.tree, &mut slots)?;
        let n = slots.len();
        Some(Tab {
            focus: saved.focus.min(n - 1),
            slots,
            tree,
            zoomed: saved.zoomed && n > 1,
            activity: false,
            drawn_progress: None,
            name: saved.name,
            broadcast: false,
            color: saved.color.and_then(|c| TAB_COLORS.iter().position(|(name, _)| *name == c)),
        })
    }

    /// Bring back the tab closed most recently, where it was.
    fn reopen_tab(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let Some((at, saved)) = state.closed.pop() else {
            self.toast("No closed tabs to reopen");
            return;
        };
        let Some(tab) = self.restore_tab(saved) else { return };
        let Some(state) = self.state.as_mut() else { return };
        let at = at.min(state.tabs.len());
        state.tabs.insert(at, tab);
        state.active = at;
        self.relayout();
        self.after_tabs_changed();
    }

    /// Close every tab but the active one (`right_only`: just those after it).
    fn close_other_tabs(&mut self, event_loop: &ActiveEventLoop, right_only: bool) {
        let Some(state) = self.state.as_ref() else { return };
        let active = state.active;
        for i in (0..state.tabs.len()).rev() {
            if i > active || (!right_only && i < active) {
                self.close_tab(event_loop, i);
            }
        }
    }

    /// Take the focused pane out of its split into a tab of its own.
    fn pane_to_tab(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let Some(tab) = state.tabs.get_mut(state.active) else { return };
        if tab.slots.len() < 2 {
            self.toast("This pane is the whole tab already");
            return;
        }
        let id = tab.pane().id;
        let next = tab.tree.remove(id);
        let slot = tab.slots.remove(tab.focus);
        tab.zoomed = false;
        tab.focus = next.and_then(|n| tab.index_of(n)).unwrap_or(0);
        if tab.slots.len() < 2 {
            tab.broadcast = false;
        }
        let at = state.active + 1;
        state.tabs.insert(at, Tab::new(slot));
        state.active = at;
        self.relayout();
        self.after_tabs_changed();
    }

    /// Start the panes of a saved split tree; slots come out in left-to-right order.
    fn restore_node(&mut self, node: &SavedNode, slots: &mut Vec<Slot>) -> Option<Node> {
        match node {
            SavedNode::Pane { profile, cwd, distro, .. } => {
                let fallback = self.config.default_profile_index(&self.profiles);
                let i = restore_profile(&self.profiles, profile, cwd.as_deref(), distro.as_deref(), fallback, self.wsl_profile_index());
                let mut profile = self.profiles.get(i)?.clone();
                if let Some(cwd) = cwd {
                    start_in(&mut profile, cwd);
                }
                let mut slot = self.spawn(&profile)?;
                slot.restore(node, self.config.window.restore_claude);
                let id = slot.pane.id;
                slots.push(slot);
                Some(Node::Leaf(id))
            }
            SavedNode::Split { dir, ratio, a, b } => {
                let a = self.restore_node(a, slots);
                let b = self.restore_node(b, slots);
                match (a, b) {
                    (Some(a), Some(b)) => Some(Node::Split { dir: (*dir).into(), ratio: ratio.clamp(0.1, 0.9), a: Box::new(a), b: Box::new(b) }),
                    (one, None) | (None, one) => one,
                }
            }
        }
    }

    /// Type queued commands in the panes whose shell is ready.
    fn send_pending(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        if !send_queued(&mut state.tabs, state.active, &mut state.resumed_at, Instant::now()) {
            return;
        }
        state.window.request_redraw();
        if state.tabs.iter().flat_map(|t| &t.slots).any(Slot::waits_to_resume) {
            // The next tick may be a little too soon, and the one after is late.
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                std::thread::sleep(RESUME_EVERY);
                let _ = proxy.send_event(UserEvent::ResumeNext);
            });
        }
    }

    /// A new tab with the active pane's shell, in the same directory.
    fn duplicate_tab(&mut self) {
        let Some(state) = self.state.as_ref() else { return };
        let Some(tab) = state.tabs.get(state.active) else { return };
        let pane = tab.pane();
        let mut profile = self.profiles.iter().find(|p| p.name == pane.profile.name).cloned().unwrap_or_else(|| pane.profile.clone());
        let cwd = pane.signals.lock().cwd.clone();
        if let Some(cwd) = cwd {
            start_in(&mut profile, &cwd);
        }
        let Some(slot) = self.spawn(&profile) else { return };
        let Some(state) = self.state.as_mut() else { return };
        let at = state.active + 1;
        state.tabs.insert(at, Tab::new(slot));
        state.active = at;
        self.after_tabs_changed();
    }

    /// Ask for the active tab's name in the palette, starting from the current one.
    fn start_rename(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let query = state.tabs.get(state.active).and_then(|t| t.name.clone()).unwrap_or_default();
        state.commands = Some(PaletteState { query, selected: 0, prompt: Some(Prompt::Rename), ..Default::default() });
        state.window.request_redraw();
    }

    fn ask_agent_task(&mut self) {
        let Some(state) = self.state.as_ref() else { return };
        let in_repo = state.tabs.get(state.active).is_some_and(|t| self.git.get(t.pane().id).is_some());
        if !in_repo {
            self.toast("Agents start from a tab inside a git repo: cd into one first");
            return;
        }
        let Some(state) = self.state.as_mut() else { return };
        state.commands = Some(PaletteState { query: String::new(), selected: 0, prompt: Some(Prompt::Agent), ..Default::default() });
        state.window.request_redraw();
    }

    /// Start Claude Code on `task` in a new tab, in a git worktree of its own
    /// (`claude --worktree`), from the active pane's repo; in permission mode `mode`
    /// if you picked that.
    fn start_agent(&mut self, task: &str, mode: Option<&str>) {
        let Some(state) = self.state.as_ref() else { return };
        let Some(tab) = state.tabs.get(state.active) else { return };
        let pane = tab.pane();
        let Some(repo) = self.git.get(pane.id) else {
            self.toast("Agents start from a tab inside a git repo: cd into one first");
            return;
        };
        // Claude Code keeps worktrees in <repo>/.claude/worktrees/<name>.
        let base = crate::claude::worktree_name(task);
        let taken = |n: &str| repo.root.join(".claude").join("worktrees").join(n).exists();
        let name = std::iter::once(base.clone()).chain((2..).map(|i| format!("{base}-{i}"))).find(|n| !taken(n)).unwrap_or(base);

        let mut profile = self.profiles.iter().find(|p| p.name == pane.profile.name).cloned().unwrap_or_else(|| pane.profile.clone());
        let cwd = pane.signals.lock().cwd.clone();
        if let Some(cwd) = cwd {
            start_in(&mut profile, &cwd);
        }
        let command = crate::claude::agent_command(profile.shell_kind(), &self.config.claude.agent_args, mode, &name, task) + "\r";
        let Some(mut slot) = self.spawn(&profile) else { return };
        slot.pending = Some((command, Instant::now()));
        let Some(state) = self.state.as_mut() else { return };
        let at = state.active + 1;
        let mut tab = Tab::new(slot);
        tab.name = Some(name.clone());
        state.tabs.insert(at, tab);
        state.active = at;
        self.after_tabs_changed();
        self.toast(format!("Starting Claude in worktree {name}"));
    }

    /// Move tab `from` to `to`, keeping the same tab active.
    fn move_tab(&mut self, from: usize, to: usize) {
        let Some(state) = self.state.as_mut() else { return };
        if from == to || from >= state.tabs.len() || to >= state.tabs.len() {
            return;
        }
        let active = state.tabs[state.active].pane().id;
        let tab = state.tabs.remove(from);
        state.tabs.insert(to, tab);
        state.active = state.tabs.iter().position(|t| t.pane().id == active).unwrap_or(0);
        state.window.request_redraw();
    }

    /// (Re-)register the global hotkey when the setting changes.
    fn register_hotkey(&mut self) {
        let want = self.config.window.global_hotkey.trim().to_string();
        if want != self.hotkey {
            self.hotkey = want.clone();
            crate::hotkey::register(&want);
        }
    }

    /// The global hotkey: bring nterm up, or put it away if it's already in front.
    fn toggle_window(&mut self) {
        let Some(state) = self.state.as_ref() else { return };
        let w = &state.window;
        if state.focused && w.is_minimized() != Some(true) {
            w.set_minimized(true);
        } else {
            w.set_visible(true);
            w.set_minimized(false);
            w.focus_window();
        }
    }

    /// The Claude sessions that may want you, and the pane you are in.
    fn attention(state: &WindowState) -> (Vec<crate::claude::Candidate>, Option<PaneId>) {
        let slots = state.tabs.iter().flat_map(|t| &t.slots);
        let all = slots.filter_map(|s| Some(crate::claude::Candidate::new(s.pane.id, s.claude.as_ref()?, s.unread))).collect();
        (all, state.tabs.get(state.active).map(|t| t.pane().id))
    }

    /// Go to the next Claude session that needs you, else one that finished unseen.
    fn next_attention(&mut self) {
        let Some(state) = self.state.as_ref() else { return };
        let (all, here) = Self::attention(state);
        match crate::claude::next_attention(&all, here) {
            Some(id) => self.focus_pane(id),
            None if all.iter().any(|c| c.waiting.is_some()) => self.toast("Nothing else needs you"),
            None => self.toast("Nothing needs you"),
        }
    }

    /// Show the tab and pane a notification was about.
    fn focus_pane(&mut self, id: PaneId) {
        let Some(state) = self.state.as_ref() else { return };
        state.window.set_minimized(false);
        state.window.focus_window();
        let Some((i, si)) = state.tabs.iter().enumerate().find_map(|(i, t)| t.index_of(id).map(|s| (i, s))) else { return };
        self.select_tab(i);
        self.focus_slot(si);
    }

    /// A desktop notification that brings back `pane` when clicked.
    fn notify(&self, pane: PaneId, title: &str, body: &str) {
        if !self.config.notifications.enabled {
            return;
        }
        let proxy = self.proxy.clone();
        crate::notify::send(title, body, move || {
            let _ = proxy.send_event(UserEvent::FocusPane(pane));
        });
    }

    /// After output: report commands that finished while you weren't watching, and
    /// pass on notifications programs asked for.
    fn check_finished(&mut self, id: PaneId) {
        let Some(state) = self.state.as_mut() else { return };
        let Some((index, si)) = state.tabs.iter().enumerate().find_map(|(i, t)| t.index_of(id).map(|s| (i, s))) else { return };
        let watching = state.focused && index == state.active && si == state.tabs[index].focus;
        let tab_title = state.tabs[index].title().to_string();
        let slot = &mut state.tabs[index].slots[si];
        let (finished, asked) = {
            let mut signals = slot.pane.signals.lock();
            let asked = std::mem::take(&mut signals.notifications);
            let last = signals.exits.back().copied().filter(|&(n, _)| n > slot.seen_exit);
            let finished = last.map(|(n, code)| (n, code, signals.duration(n)));
            (finished, asked)
        };
        let min = self.config.notifications.command_seconds;
        let mut report = None;
        if let Some((n, code, duration)) = finished {
            slot.seen_exit = n;
            if let Some(d) = duration.filter(|d| min > 0 && d.as_secs() >= min && !watching) {
                let command = {
                    let term = slot.pane.term.lock();
                    crate::marks::prompt_line(&term, n).and_then(|l| crate::marks::command_text(&term, l))
                };
                let command = command.unwrap_or_else(|| "The command".into());
                let took = crate::marks::human_duration(d);
                let (title, body) = if code == 0 {
                    (format!("✓ {}", middle_truncate(&command, 60)), format!("Finished in {took} · {tab_title}"))
                } else {
                    (format!("✗ {}", middle_truncate(&command, 60)), format!("Failed with exit code {code} after {took} · {tab_title}"))
                };
                report = Some((title, body));
            }
        }
        // Both land in the same place, and either is lost if it isn't shown now.
        let route = route(state.focused, index == state.active, si == state.tabs[index].focus);
        let news = report.is_some() || (self.config.notifications.programs && !asked.is_empty());
        if news && route.dot {
            state.tabs[index].activity = true;
        }
        if news && !route.toast {
            flash(state, &self.config);
        }
        if let Some((title, body)) = report {
            if route.toast {
                self.toast(format!("{title} — {body}"));
            } else {
                self.notify(id, &title, &body);
            }
        }
        if self.config.notifications.programs {
            for (title, body) in asked {
                if route.toast {
                    self.toast(asked_toast(&title, &body, &tab_title, watching));
                } else {
                    self.notify(id, if title.is_empty() { &tab_title } else { &title }, &body);
                }
            }
        }
    }

    fn after_tabs_changed(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        state.quick = None;
        if state.copy_mode.take().is_some()
            && let Some(tab) = state.tabs.get(state.active) {
                tab.pane().term.lock().selection = None;
            }
        let focused = state.focused;
        for (i, tab) in state.tabs.iter_mut().enumerate() {
            for (si, slot) in tab.slots.iter().enumerate() {
                slot.pane.term.lock().is_focused = focused && i == state.active && si == tab.focus;
            }
        }
        state.cursor_anim = None;
        if let Some(tab) = state.tabs.get_mut(state.active) {
            tab.activity = false;
            state.window.set_title(&format!("{} — nterm", tab.title()));
        }
        let focused_pid = state.tabs.get(state.active).and_then(|t| t.pane().pid);
        self.monitor.watch(state.tabs.iter().flat_map(|t| t.slots.iter().filter_map(|s| s.pane.pid)).collect(), focused_pid);
        state.window.request_redraw();
    }

    /// Re-fit every pane to the current layout (after resize, DPI, font or split changes).
    fn relayout(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let layout = state.renderer.layout();
        // A minimized window reports a tiny size on Windows. Passing that on makes
        // every program (Claude Code included) reflow its output a few columns wide,
        // and that text stays narrow in the scrollback. Keep the old size instead;
        // restoring the window sends the real one.
        let tiny = layout.width < 240.0 * layout.scale || layout.height < 120.0 * layout.scale;
        if state.window.is_minimized() == Some(true) || tiny {
            log::debug!("not resizing panes to {}x{} (minimized or tiny)", layout.width, layout.height);
            return;
        }
        let (cell_width, cell_height) = (layout.cell_w as u16, layout.cell_h as u16);
        for tab in &mut state.tabs {
            let (geoms, _) = tab_geometry(&layout, tab);
            for g in geoms {
                tab.slots[g.slot].pane.resize(GridSize { cols: g.cols, lines: g.lines, cell_width, cell_height });
            }
        }
        state.window.request_redraw();
    }

    fn reload_config(&mut self) {
        let mtime = Config::modified();
        if mtime == self.config_mtime {
            return;
        }
        self.config_mtime = mtime;
        match Config::load() {
            Ok(config) => {
                log::info!("config reloaded");
                self.profiles = config.all_profiles();
                self.config = config;
                if let Some(state) = self.state.as_mut() {
                    state.renderer.apply_config(&self.config);
                }
                self.register_hotkey();
                self.relayout();
            }
            Err(e) => log::error!("config error, keeping the previous one: {e:#}"),
        }
    }

    /// Ask for the timer's frame if it's due.
    fn run_timer(&mut self) {
        if let Some(state) = self.state.as_mut()
            && state.pace.fire(Instant::now()) {
                state.window.request_redraw();
            }
    }

    /// Draw what a program printed: now, or with whatever else arrives in the next moment.
    fn output_redraw(state: &mut WindowState) {
        if state.pace.output(Instant::now(), state.focused, state.blink_epoch) {
            state.window.request_redraw();
        }
    }

    fn handle_term_event(&mut self, event_loop: &ActiveEventLoop, id: PaneId, event: TermEvent) {
        let Some(state) = self.state.as_mut() else { return };
        let Some((index, si)) = state.tabs.iter().enumerate().find_map(|(i, t)| t.index_of(id).map(|s| (i, s))) else { return };
        let is_active = index == state.active;
        let tab = &mut state.tabs[index];
        let is_focus = si == tab.focus;
        let slot = &mut tab.slots[si];
        match event {
            TermEvent::Wakeup => {
                slot.pane.woke();
                let first = !is_active && !tab.activity;
                if first {
                    tab.activity = true;
                }
                let (claude, news, progress) = {
                    let signals = slot.pane.signals.lock();
                    let news = !signals.notifications.is_empty() || signals.exits.back().is_some_and(|&(n, _)| n > slot.seen_exit);
                    (!signals.claude.is_empty(), news, signals.progress)
                };
                let claude = claude || slot.resumed_news();
                if news {
                    self.check_finished(id);
                    let Some(state) = self.state.as_mut() else { return };
                    Self::output_redraw(state);
                    return;
                }
                // The tab's bar is its focused pane's.
                let progress = if is_focus { progress } else { tab.drawn_progress };
                if claude || is_active || background_output_shows(first, tab.drawn_progress, progress) {
                    Self::output_redraw(state);
                }
            }
            // Windows would call it wsl.exe or git.exe.
            TermEvent::Title(_) | TermEvent::ResetTitle if slot.viewer => {}
            TermEvent::Title(title) => {
                slot.pane.title = Some(title);
                if is_active && is_focus && tab.name.is_none() {
                    state.window.set_title(&format!("{} — nterm", slot.pane.display_title()));
                }
                Self::output_redraw(state);
            }
            TermEvent::ResetTitle => {
                slot.pane.title = None;
                Self::output_redraw(state);
            }
            TermEvent::PtyWrite(text) => slot.pane.write(text.into_bytes()),
            TermEvent::ClipboardStore(_, text) => {
                if let Some(cb) = state.clipboard.as_mut() {
                    let _ = cb.set_text(text);
                }
            }
            TermEvent::ClipboardLoad(_, format) => {
                let text = state.clipboard.as_mut().and_then(|cb| cb.get_text().ok()).unwrap_or_default();
                slot.pane.write(format(&text).into_bytes());
            }
            TermEvent::ColorRequest(index, format) => {
                let palette = state.renderer.palette();
                let color = slot.pane.term.lock().colors()[index].unwrap_or_else(|| {
                    let c = match index {
                        256 => palette.foreground,
                        257 => palette.background,
                        258 => palette.cursor,
                        i => palette.colors[i.min(255)],
                    };
                    Rgb { r: (c[0] * 255.0) as u8, g: (c[1] * 255.0) as u8, b: (c[2] * 255.0) as u8 }
                });
                slot.pane.write(format(color).into_bytes());
            }
            TermEvent::TextAreaSizeRequest(format) => {
                let size = slot.pane.size();
                slot.pane.write(
                    format(alacritty_terminal::event::WindowSize {
                        num_lines: size.lines as u16,
                        num_cols: size.cols as u16,
                        cell_width: size.cell_width,
                        cell_height: size.cell_height,
                    })
                    .into_bytes(),
                );
            }
            TermEvent::Bell => {
                if self.config.window.visual_bell && is_active {
                    state.bell = Some((id, Instant::now()));
                    state.window.request_redraw();
                }
                flash(state, &self.config);
            }
            TermEvent::ChildExit(status) => {
                slot.exit_code = status.code();
            }
            TermEvent::Exit => {
                // Close quietly on success; keep a failed shell open so its output can be read.
                match slot.exit_code {
                    code if slot.viewer || code.is_some_and(|c| c != 0) => {
                        slot.pane.exited = true;
                        state.window.request_redraw();
                    }
                    _ => self.close_pane(event_loop, index, si),
                }
            }
            TermEvent::MouseCursorDirty | TermEvent::CursorBlinkingChange => {}
        }
    }

    // --- Input ---

    /// Paste the clipboard's text, or a screenshot as a file; false if it holds neither.
    fn paste(&mut self) -> bool {
        let Some(state) = self.state.as_mut() else { return false };
        let Some(text) = state.clipboard.as_mut().and_then(|cb| cb.get_text().ok()).filter(|t| !t.is_empty()) else {
            return self.paste_image();
        };
        // A single line with a trailing newline would run straight away.
        let trimmed = text.trim_end_matches(['\r', '\n']);
        let text = if self.config.clipboard.trim_paste && !trimmed.contains('\n') { trimmed.to_string() } else { text };
        // Without bracketed paste the shell runs every line as it arrives: ask first.
        let bracketed = state.tabs.get(state.active).is_some_and(|t| t.pane().term.lock().mode().contains(TermMode::BRACKETED_PASTE));
        if self.config.clipboard.warn_multiline && !bracketed && text.trim_end().contains('\n') {
            state.commands = Some(PaletteState { query: String::new(), selected: 0, prompt: Some(Prompt::Paste), paste: Some(text), ..Default::default() });
            state.window.request_redraw();
            return true;
        }
        self.paste_text(&text, None);
        true
    }

    /// A screenshot on the clipboard: save it as a PNG and paste its path, the way
    /// the pane's shell spells it. Claude Code attaches a pasted image path as an image.
    fn paste_image(&mut self) -> bool {
        let Some(state) = self.state.as_mut() else { return false };
        let Some(img) = state.clipboard.as_mut().and_then(|cb| cb.get_image().ok()) else { return false };
        let Some(kind) = state.tabs.get(state.active).map(|t| t.pane().profile.kind) else { return false };
        let dir = std::env::temp_dir().join("nterm-paste");
        let name = format!("screenshot-{}.png", chrono::Local::now().format("%Y%m%d-%H%M%S"));
        let path = dir.join(&name);
        let saved = std::fs::create_dir_all(&dir).map_err(anyhow::Error::from).and_then(|()| {
            let file = std::fs::File::create(&path)?;
            let mut enc = png::Encoder::new(std::io::BufWriter::new(file), img.width as u32, img.height as u32);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header()?.write_image_data(&img.bytes)?;
            Ok(())
        });
        if let Err(e) = saved {
            log::warn!("saving the pasted image: {e:#}");
            self.toast(format!("Couldn't save the screenshot: {e}"));
            return true;
        }
        let text = format!("{} ", input::dropped_path(kind, &path.to_string_lossy()));
        self.paste_text(&text, Some(format!("Pasted the screenshot as {name} ({}×{})", img.width, img.height)));
        true
    }

    /// Paste `text` into the active tab, and say that it's `done` if it went as usual.
    fn paste_text(&mut self, text: &str, done: Option<String>) {
        let Some(tab) = self.state.as_mut().and_then(|s| s.tabs.get_mut(s.active)) else { return };
        if let Some(msg) = tab.paste(text, done) {
            self.toast(msg);
        }
    }

    /// Type a dropped file's path into the pane under the mouse, as its shell spells it.
    fn drop_file(&mut self, path: &std::path::Path) {
        let Some(state) = self.state.as_ref() else { return };
        let (x, y) = (state.mouse.x as f32, state.mouse.y as f32);
        if let Some(g) = Self::geom_at(state, x, y)
            && state.tabs.get(state.active).is_some_and(|t| t.focus != g.slot) {
                self.focus_slot(g.slot);
            }
        let Some(state) = self.state.as_mut() else { return };
        let Some(tab) = state.tabs.get_mut(state.active) else { return };
        let pane = tab.pane();
        let text = format!("{} ", input::dropped_path(pane.profile.kind, &path.to_string_lossy()));
        let mode = *pane.term.lock().mode();
        pane.scroll(Scroll::Bottom);
        let dropped = tab.slots[tab.focus].type_input(input::paste_bytes(&text, mode));
        state.window.focus_window();
        if dropped {
            self.toast(NOT_RESUMED);
        }
    }

    /// Copy the selection and clear it; returns false if there was nothing selected.
    fn copy(&mut self) -> bool {
        let copied = self.copy_selection(true);
        if copied {
            self.toast("Copied");
        }
        copied
    }

    fn copy_selection(&mut self, clear: bool) -> bool {
        let Some(state) = self.state.as_mut() else { return false };
        let Some(tab) = state.tabs.get(state.active) else { return false };
        let text = {
            let mut term = tab.pane().term.lock();
            let text = term.selection_to_string();
            if clear {
                term.selection = None;
            }
            text
        };
        match text.filter(|t| !t.is_empty()) {
            Some(text) => {
                if let Some(cb) = state.clipboard.as_mut() {
                    let _ = cb.set_text(text);
                }
                state.window.request_redraw();
                true
            }
            None => false,
        }
    }

    fn handle_search_key(&mut self, event: &KeyEvent) {
        let Some(state) = self.state.as_mut() else { return };
        let mods = state.modifiers;
        let Some(search) = state.search.as_mut() else { return };
        let Some(tab) = state.tabs.get(state.active) else { return };
        let mut changed = false;
        match &event.logical_key {
            Key::Named(NamedKey::Escape) => {
                state.search = None;
                tab.pane().scroll(Scroll::Bottom);
                state.window.request_redraw();
                return;
            }
            Key::Named(NamedKey::Tab) => {
                search.history_mode = !search.history_mode;
                changed = true;
            }
            Key::Named(NamedKey::Enter) if search.history_mode => {
                if let Some(text) = search.selected_text().map(str::to_owned)
                    && let Some(cb) = state.clipboard.as_mut() {
                        let _ = cb.set_text(text);
                        search.flash = Some("copied");
                    }
            }
            Key::Named(NamedKey::Enter) => search.step(&mut tab.pane().term.lock(), !mods.shift_key()),
            Key::Named(NamedKey::ArrowUp) if search.history_mode => search.move_selection(-1),
            Key::Named(NamedKey::ArrowDown) if search.history_mode => search.move_selection(1),
            Key::Named(NamedKey::PageUp) if search.history_mode => search.move_selection(-10),
            Key::Named(NamedKey::PageDown) if search.history_mode => search.move_selection(10),
            Key::Named(NamedKey::ArrowUp) => search.step(&mut tab.pane().term.lock(), true),
            Key::Named(NamedKey::ArrowDown) => search.step(&mut tab.pane().term.lock(), false),
            Key::Named(NamedKey::Backspace) => {
                if mods.control_key() {
                    let trimmed = search.query.trim_end();
                    let cut = trimmed.rfind(char::is_whitespace).map_or(0, |i| i + 1);
                    search.query.truncate(cut);
                } else {
                    search.query.pop();
                }
                changed = true;
            }
            _ if mods.alt_key() && !mods.control_key() && input::physical_char(event.physical_key) == Some('r') => {
                search.regex_mode = !search.regex_mode;
                changed = true;
            }
            _ if mods.alt_key() && !mods.control_key() && input::physical_char(event.physical_key) == Some('w') => {
                search.whole_word = !search.whole_word;
                changed = true;
            }
            _ if mods.control_key() && input::physical_char(event.physical_key) == Some('v') => {
                if let Some(text) = state.clipboard.as_mut().and_then(|cb| cb.get_text().ok()) {
                    search.query.push_str(text.lines().next().unwrap_or_default());
                    changed = true;
                }
            }
            _ if mods.control_key() && input::physical_char(event.physical_key) == Some('f') => {}
            _ => {
                if let Some(text) = event.text.as_deref().filter(|_| !mods.control_key() || mods.alt_key()) {
                    let printable: String = text.chars().filter(|c| !c.is_control()).collect();
                    if !printable.is_empty() {
                        search.query.push_str(&printable);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            search.update(&mut tab.pane().term.lock(), &self.proxy);
        }
        state.window.request_redraw();
    }

    fn command_list(&self) -> Vec<Command> {
        let mut out = Vec::new();
        let Some(state) = self.state.as_ref() else { return out };
        match state.commands.as_ref().and_then(|p| Some((p.prompt?, p.query.trim()))) {
            Some((Prompt::Commit, msg)) => {
                if msg.is_empty() {
                    return out;
                }
                let git = state.commands.as_ref().map_or("git", |p| &p.git);
                for (i, (label, command)) in crate::sidepanel::commits(git, msg).into_iter().enumerate() {
                    out.push(Command::new(label, if i == 0 { "Enter" } else { "" }, Action::RunCommand(command)));
                }
                return out;
            }
            Some((Prompt::VaultToken, token)) => {
                if !token.is_empty() {
                    out.push(Command::new("Log in to Vault with this token (saved to ~/.vault-token)", "Enter", Action::VaultToken(token.to_string())));
                }
                return out;
            }
            Some((Prompt::EnvName, name)) => {
                let valid = name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                if valid {
                    out.push(Command::new(format!("Open a tab with ${name} set"), "Enter", Action::SecretEnv(name.to_string())));
                }
                return out;
            }
            Some((Prompt::Rename, name)) => {
                let label = if name.is_empty() { "Use the program's title".to_string() } else { format!("Rename tab to \u{201c}{name}\u{201d}") };
                out.push(Command::new(label, "Enter", Action::NameTab(Some(name.to_string()).filter(|n| !n.is_empty()))));
                return out;
            }
            Some((Prompt::Paste, _)) => {
                let text = state.commands.as_ref().and_then(|p| p.paste.clone()).unwrap_or_default();
                let n = text.lines().count();
                let one_line = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
                out.push(Command::new(format!("Paste {n} lines (each one runs)"), "Enter", Action::PasteText(text)));
                out.push(Command::new("Paste as one line", "", Action::PasteText(one_line)));
                return out;
            }
            Some((Prompt::TabColor, _)) => {
                let current = state.tabs.get(state.active).and_then(|t| t.color);
                for (i, (name, hex)) in TAB_COLORS.iter().enumerate() {
                    let hint = if current == Some(i) { "current" } else { "" };
                    out.push(Command { dot: Some(hex_color(*hex)), ..Command::new(format!("Color the tab {name}"), hint, Action::SetTabColor(Some(i))) });
                }
                out.push(Command::new("No color", "", Action::SetTabColor(None)));
                return out;
            }
            Some((Prompt::Recent, _)) => {
                if let Some(p) = state.commands.as_ref() {
                    for (cmd, tab) in &p.recent {
                        out.push(Command::new(cmd.clone(), tab.clone(), Action::TypeText(cmd.clone())));
                    }
                }
                return out;
            }
            Some((Prompt::Agent, task)) => {
                let label = if task.is_empty() {
                    "Start Claude in a new worktree, and tell it there".to_string()
                } else {
                    format!("Start Claude on \u{201c}{task}\u{201d} in worktree {}", crate::claude::worktree_name(task))
                };
                // What the config adds shows, too.
                let args = self.config.claude.agent_args.join(" ");
                let hint = if args.is_empty() { "Enter".to_string() } else { format!("with {}", middle_truncate(&args, 24)) };
                out.push(Command { dot: Some(CLAUDE_COLOR), ..Command::new(label, hint, Action::StartAgent(task.to_string(), None)) });
                let session = state.tabs.get(state.active).and_then(|t| t.slot().claude.as_ref()).filter(|c| c.status != nterm_claude::Status::Ended);
                if let Some(mode) = session.and_then(|c| c.permission_mode.clone())
                    && let Some(label) = crate::claude::same_mode_label(&mode)
                {
                    out.push(Command { dot: Some(CLAUDE_COLOR), ..Command::new(label, "", Action::StartAgent(task.to_string(), Some(mode))) });
                }
                return out;
            }
            None => {}
        }
        for (i, p) in self.profiles.iter().enumerate() {
            let hint = if i == self.config.default_profile_index(&self.profiles) { "Ctrl+Shift+T" } else { "" };
            out.push(Command { dot: Some(profile_color(p)), ..Command::new(format!("New tab: {}", p.name), hint, Action::NewTab(i)) });
        }
        for (i, t) in state.tabs.iter().enumerate().filter(|&(i, _)| i != state.active) {
            let hint = if i < 9 { format!("Ctrl+Alt+{}", i + 1) } else { String::new() };
            let claude = t.claude().map(|c| format!("  ✳ {}", crate::claude::label(c))).unwrap_or_default();
            out.push(Command {
                dot: Some(profile_color(&t.pane().profile)),
                ..Command::new(format!("Go to tab {}: {}{claude}", i + 1, t.title()), hint, Action::GoToTab(i))
            });
        }
        out.extend(crate::commands::actions());
        for name in nterm_config::themes::all_names() {
            let name = name.as_str();
            let current = self.config.theme.name.eq_ignore_ascii_case(name);
            let accent = nterm_config::themes::load(name).map(|t| Palette::from_theme(&t).accent);
            out.push(Command { dot: accent, ..Command::new(format!("Theme: {name}"), if current { "current" } else { "" }, Action::SetTheme(name.to_string())) });
        }
        out
    }

    fn handle_palette_key(&mut self, event_loop: &ActiveEventLoop, event: &KeyEvent) {
        let commands = self.command_list();
        let Some(state) = self.state.as_mut() else { return };
        let mods = state.modifiers;
        let Some(palette) = state.commands.as_mut() else { return };
        let n = crate::commands::filter(&commands, palette.filter()).len();
        match &event.logical_key {
            Key::Named(NamedKey::Escape) => state.commands = None,
            Key::Named(NamedKey::ArrowDown) if n > 0 => palette.selected = (palette.selected + 1) % n,
            Key::Named(NamedKey::ArrowUp) if n > 0 => palette.selected = (palette.selected + n - 1) % n,
            Key::Named(NamedKey::PageDown) if n > 0 => palette.selected = (palette.selected + 8).min(n - 1),
            Key::Named(NamedKey::PageUp) => palette.selected = palette.selected.saturating_sub(8),
            Key::Named(NamedKey::Enter) => {
                let hits = crate::commands::filter(&commands, palette.filter());
                let action = hits.get(palette.selected).map(|(i, _)| commands[*i].action.clone());
                state.commands = None;
                state.window.request_redraw();
                if let Some(action) = action {
                    self.run_action(event_loop, action);
                }
                return;
            }
            Key::Named(NamedKey::Backspace) => {
                if mods.control_key() {
                    let trimmed = palette.query.trim_end();
                    let cut = trimmed.rfind(char::is_whitespace).map_or(0, |i| i + 1);
                    palette.query.truncate(cut);
                } else {
                    palette.query.pop();
                }
                palette.selected = 0;
            }
            _ if mods.control_key() && mods.shift_key() && input::physical_char(event.physical_key) == Some('p') => {
                state.commands = None;
            }
            _ if mods.control_key() && input::physical_char(event.physical_key) == Some('v') => {
                if let Some(text) = state.clipboard.as_mut().and_then(|cb| cb.get_text().ok()) {
                    palette.query.push_str(text.lines().next().unwrap_or_default());
                    palette.selected = 0;
                }
            }
            _ => {
                if let Some(text) = event.text.as_deref().filter(|_| !mods.control_key() || mods.alt_key()) {
                    let printable: String = text.chars().filter(|c| !c.is_control()).collect();
                    if !printable.is_empty() {
                        palette.query.push_str(&printable);
                        palette.selected = 0;
                    }
                }
            }
        }
        state.window.request_redraw();
    }

    /// Open the side panel on `tab`, switch to it, or close it if it's showing.
    fn toggle_side(&mut self, tab: SideTab) {
        let Some(state) = self.state.as_mut() else { return };
        let close = state.side.as_ref().is_some_and(|s| s.tab == tab);
        if close {
            state.side = None;
            state.renderer.set_side_panel(0);
        } else {
            match state.side.as_mut() {
                Some(s) => {
                    s.tab = tab;
                    s.scroll = 0;
                }
                None => state.side = Some(SidePanel { tab, ..SidePanel::default() }),
            }
            state.renderer.set_side_panel(self.config.window.side_panel_width.clamp(30, 120));
            match tab {
                SideTab::Agents => self.usage.refresh(),
                SideTab::Git => self.refresh_git_panel(true),
                SideTab::Ci => {
                    self.actions.set_repos(self.ci_repos());
                    self.actions.set_discover(self.config.panels.ci_all_repos);
                    self.actions.set_active(true);
                }
                SideTab::Runners => self.runners.set_active(true),
                SideTab::A32 => self.a32.set_active(true),
                SideTab::Vault => self.secrets.set_active(true),
            }
        }
        self.relayout();
        if let Some(state) = self.state.as_ref() {
            state.window.request_redraw();
        }
    }

    /// A tab running `a32 shell|chat <id>`, in WSL when there is one. The API key
    /// reaches it as environment, never typed.
    fn open_a32(&mut self, id: &str, what: &str) {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return;
        }
        let login = match self.a32.login() {
            Ok(l) => l,
            Err(e) => return self.toast(e),
        };
        let Some(mut profile) = self.profiles.get(self.wsl_profile_index()).cloned() else { return };
        profile.env.insert("A32_URL".into(), login.url);
        profile.env.insert("A32_API_KEY".into(), login.key);
        self.open_with(profile, format!("a32 {what} {id}\r"), Some(format!("a32 {what} {id}")));
    }

    /// The default profile if it's WSL, else the first WSL one, else the default.
    fn wsl_profile_index(&self) -> usize {
        let default = self.config.default_profile_index(&self.profiles);
        if self.profiles.get(default).is_some_and(|p| p.kind == ProfileKind::Wsl) {
            default
        } else {
            self.profiles.iter().position(|p| p.kind == ProfileKind::Wsl).unwrap_or(default)
        }
    }

    /// A new tab of `profile` with `typed` typed at its prompt once it's ready.
    fn open_with(&mut self, profile: Profile, typed: String, name: Option<String>) {
        let Some(mut slot) = self.spawn(&profile) else { return };
        if !typed.is_empty() {
            slot.pending = Some((typed, Instant::now()));
        }
        let Some(state) = self.state.as_mut() else { return };
        let mut tab = Tab::new(slot);
        tab.name = name;
        state.tabs.push(tab);
        state.active = state.tabs.len() - 1;
        self.after_tabs_changed();
    }

    /// Use the secrets the vault panel fetched, and learn their values for masking.
    fn take_secrets(&mut self) {
        for v in self.secrets.take_seen() {
            if v.chars().count() >= 4 && !self.masked.contains(&v) {
                self.masked.push(v);
            }
        }
        let Some(delivery) = self.secrets.take_delivery() else { return };
        let d = match delivery {
            Ok(d) => d,
            Err(e) => return self.toast(e),
        };
        match d.how {
            crate::vault::Use::Copy => match crate::vault::copy_secret(d.value) {
                Ok(()) => self.toast(format!("Copied {} · clears in 30 s", d.label)),
                Err(e) => self.toast(format!("Couldn't copy: {e}")),
            },
            crate::vault::Use::Env(name) => {
                // A tab like the focused one, in the same folder, with the variable set.
                let Some(state) = self.state.as_ref() else { return };
                let Some(tab) = state.tabs.get(state.active) else { return };
                let pane = tab.pane();
                let mut profile = self.profiles.iter().find(|p| p.name == pane.profile.name).cloned().unwrap_or_else(|| pane.profile.clone());
                if let Some(cwd) = pane.signals.lock().cwd.clone() {
                    start_in(&mut profile, &cwd);
                }
                profile.env.insert(name.clone(), d.value);
                self.open_with(profile, String::new(), Some(format!("${name}")));
                self.toast(format!("This tab has ${name} ({})", d.label));
            }
        }
    }

    /// GitHub repositories for the CI tab: the focused pane's, the other panes',
    /// then the configured ones.
    fn ci_repos(&self) -> Vec<nterm_git::GitHubRepo> {
        let mut out: Vec<nterm_git::GitHubRepo> = Vec::new();
        if let Some(state) = self.state.as_ref() {
            let focused = state.tabs.get(state.active).map(|t| t.pane().id);
            let mut panes: Vec<_> = state.tabs.iter().flat_map(|t| t.slots.iter().map(|s| s.pane.id)).collect();
            panes.sort_by_key(|id| Some(*id) != focused);
            for id in panes {
                if let Some(remote) = self.git.get(id).and_then(|r| r.remote)
                    && !out.contains(&remote)
                {
                    out.push(remote);
                }
            }
        }
        for slug in &self.config.panels.ci_repos {
            let slug = slug.trim().trim_start_matches("https://github.com/").trim_end_matches('/');
            if let Some((owner, repo)) = slug.split_once('/') {
                let r = nterm_git::GitHubRepo { owner: owner.into(), repo: repo.trim_end_matches(".git").into() };
                if !out.contains(&r) {
                    out.push(r);
                }
            }
        }
        out
    }

    /// The focused pane's directory and WSL distro, for the git panel.
    fn git_target(&self) -> Option<(String, Option<String>)> {
        let state = self.state.as_ref()?;
        let slot = state.tabs.get(state.active)?.slot();
        pane_dir(slot, self.default_distro().as_deref())
    }

    /// The WSL distro a bare Linux path most likely belongs to: the first detected
    /// (wsl.exe lists the default first).
    fn default_distro(&self) -> Option<String> {
        self.profiles.iter().find_map(wsl_distro)
    }

    fn refresh_git_panel(&self, force: bool) {
        let proxy = self.proxy.clone();
        crate::sidepanel::refresh_git(&self.git_panel, self.git_target(), force, move || {
            let _ = proxy.send_event(UserEvent::Git);
        });
    }

    /// Whether a command can be typed into the focused pane.
    fn pane_ready(state: &WindowState) -> bool {
        state.tabs.get(state.active).is_some_and(|t| t.slot().ready())
    }

    /// Your plan's limits: nterm's own request, and what running sessions saw since.
    fn plan_usage(&self, state: &WindowState) -> crate::usage::Usage {
        let seen = state.tabs.iter().flat_map(|t| &t.slots).filter_map(|s| s.claude.as_ref()?.rate_limits);
        self.usage.get().with_sessions(seen, SystemTime::now())
    }

    /// What the side panel shows now.
    fn side_content(&self) -> Option<crate::sidepanel::Content> {
        let state = self.state.as_ref()?;
        let side = state.side.as_ref()?;
        let palette = state.renderer.palette();
        Some(match side.tab {
            SideTab::Agents => {
                let layout = state.renderer.layout();
                let (cols, lines) = (layout.side_cols(), layout.side_rows());
                let rows: Vec<crate::sidepanel::AgentRow> = agent_slots(&state.tabs)
                    .into_iter()
                    .filter_map(|(i, si)| {
                        let slot = &state.tabs[i].slots[si];
                        Some(crate::sidepanel::AgentRow {
                            pane: slot.pane.id,
                            place: (i + 1, (state.tabs[i].slots.len() > 1).then_some(si + 1)),
                            tab: slot.pane.display_title().to_string(),
                            session: slot.claude.as_ref()?,
                            unread: slot.unread.is_some(),
                            repo: self.git.get(slot.pane.id),
                            answering: slot.answering.as_ref().filter(|a| a.ask().is_some_and(|ask| crate::sidepanel::ask_fits(ask, cols, lines))),
                        })
                    })
                    .collect();
                let mut outdated = Vec::new();
                if let Ok(updated) = self.hooks_updated.lock() {
                    for place in rows.iter().filter_map(|r| crate::claude::outdated_hooks(r.session, &updated, cfg!(windows))) {
                        if !outdated.contains(&place) {
                            outdated.push(place);
                        }
                    }
                }
                crate::sidepanel::agents(palette, &self.plan_usage(state), &rows, &outdated, cols, SystemTime::now())
            }
            SideTab::Ci => {
                let here = state.tabs.get(state.active).and_then(|t| self.git.get(t.pane().id));
                crate::sidepanel::ci(palette, &self.actions.get(), here.as_ref(), SystemTime::now())
            }
            SideTab::Runners => crate::sidepanel::runners(palette, &self.runners.get(), &self.runner_hosts_open, SystemTime::now()),
            SideTab::A32 => crate::sidepanel::a32(palette, &self.a32.get(), SystemTime::now()),
            SideTab::Vault => crate::sidepanel::vault(palette, &self.secrets.get()),
            SideTab::Git => {
                let g = self.git_panel.lock().ok()?;
                // The pane's repo status (PR, checks) only describes the pane's own folder.
                let status = state.tabs.get(state.active).and_then(|t| self.git.get(t.pane().id)).filter(|_| !g.is_pinned());
                let slot = state.tabs.get(state.active).map(Tab::slot);
                crate::sidepanel::git(
                    palette,
                    &crate::sidepanel::GitInfo {
                        status: status.as_ref(),
                        snap: g.snap.as_ref(),
                        ready: Self::pane_ready(state),
                        marked: slot.is_some_and(|s| s.pane.signals.lock().prompts > 0),
                        viewer: slot.is_some_and(|s| s.viewer),
                        shell: slot.map_or_else(Default::default, |s| s.pane.profile.shell_kind()),
                        loading: g.busy,
                        dir: g.target.as_ref().map(|(d, _)| d.as_str()),
                        pinned: g.is_pinned(),
                        repos: &g.repos,
                    },
                )
            }
        })
    }

    /// The side panel's content and how to draw it.
    fn side_view(&self) -> Option<(crate::sidepanel::Content, nterm_render::SidePanelView)> {
        let content = self.side_content()?;
        let side = self.state.as_ref()?.side.as_ref()?;
        let max = content.items.len().saturating_sub(1);
        let view = nterm_render::SidePanelView {
            tabs: SideTab::labels(),
            active: side.tab.index(),
            items: content.items.clone(),
            scroll: side.scroll.min(max),
            hover: side.hover,
        };
        Some((content, view))
    }

    /// Whether a palette, list or menu is open over the window.
    fn popup(state: &WindowState) -> bool {
        state.commands.is_some() || state.menu.is_some() || state.agents.is_some() || state.context.is_some()
    }

    /// What is drawn over the side panel at this point.
    fn over_side(state: &WindowState, layout: &Layout, x: f32, y: f32) -> Over {
        over_side(Self::popup(state), state.search.as_ref().map(|s| s.history_mode), layout, x, y)
    }

    /// A click in the side panel; true if it was in the panel.
    fn side_click(&mut self, event_loop: &ActiveEventLoop) -> bool {
        let Some(state) = self.state.as_ref() else { return false };
        let Some(tab) = state.side.as_ref().map(|s| s.tab) else { return false };
        let (x, y) = (state.mouse.x as f32, state.mouse.y as f32);
        let layout = state.renderer.layout();
        if !layout.side.contains(x, y) {
            return false;
        }
        let Some((content, view)) = self.side_view() else { return true };
        let hit = layout.side_panel_items(&view).into_iter().find(|(r, _)| r.contains(x, y)).map(|(_, h)| h);
        match hit {
            Some(nterm_render::SideHit::Tab(i)) => self.toggle_side(SideTab::ALL[i.min(SideTab::ALL.len() - 1)]),
            Some(nterm_render::SideHit::Close) => self.toggle_side(tab),
            Some(h) => {
                if let Some(action) = content.action(h) {
                    let steady = state.side.as_ref().is_some_and(|s| s.shown.is_steady(x, y, &action, Instant::now()));
                    if action.answers() && !steady {
                        self.toast("The panel has just moved: click again");
                        return true;
                    }
                    self.side_do(event_loop, action);
                }
            }
            None => {}
        }
        true
    }

    fn side_do(&mut self, event_loop: &ActiveEventLoop, action: SideDo) {
        match action {
            SideDo::FocusPane(id) => self.focus_pane(id),
            SideDo::Choose { pane, ask, question, option } => self.with_answering(pane, |a| a.choose(&ask, question, option)),
            SideDo::Answer { pane, ask } => {
                let proxy = self.proxy.clone();
                self.with_answering(pane, |a| {
                    if let Some((ask, chosen)) = a.send(&ask) {
                        crate::answering::send(ask, chosen, move |ask| {
                            let _ = proxy.send_event(UserEvent::AnswerOver(pane, ask.into()));
                        });
                    }
                });
            }
            SideDo::UpdateHooks(places) => {
                let (proxy, updated) = (self.proxy.clone(), self.hooks_updated.clone());
                // What sessions sent until now says nothing about the new hooks.
                let mark = move |places: &[crate::claude::HookPlace], at: Option<SystemTime>| {
                    if let Ok(mut updated) = updated.lock() {
                        for p in places {
                            match at {
                                Some(at) => updated.insert(p.clone(), at),
                                None => updated.remove(p),
                            };
                        }
                    }
                };
                mark(&places, Some(SystemTime::now()));
                std::thread::spawn(move || {
                    let report = crate::claude::update_hooks(&places);
                    log::info!("claude hooks:\n{report}");
                    let result = crate::claude::update_result(&report);
                    mark(&places, result.is_ok().then(SystemTime::now));
                    let (Ok(msg) | Err(msg)) = result;
                    let _ = proxy.send_event(UserEvent::Toast(msg.into()));
                });
                self.toast("Updating Claude Code hooks…");
            }
            SideDo::OpenUrl(url) => open_url(&url),
            SideDo::Refresh => {
                let tab = self.state.as_ref().and_then(|s| s.side.as_ref()).map(|s| s.tab);
                match tab {
                    Some(SideTab::Git) => self.refresh_git_panel(true),
                    Some(SideTab::Ci) => self.actions.refresh(),
                    Some(SideTab::Runners) => self.runners.refresh(),
                    Some(SideTab::A32) => self.a32.refresh(),
                    Some(SideTab::Vault) => self.secrets.refresh(),
                    _ => self.usage.refresh(),
                }
                self.toast("Refreshing…");
            }
            SideDo::Run(cmd) => {
                let Some(state) = self.state.as_ref() else { return };
                if !Self::pane_ready(state) {
                    self.toast(PANE_BUSY);
                    return;
                }
                self.run_action(event_loop, Action::RunCommand(cmd));
                // Pick up what the command changed once it's had a moment.
                let panel = self.git_panel.clone();
                let proxy = self.proxy.clone();
                let target = self.git_target();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(1500));
                    crate::sidepanel::refresh_git(&panel, target, true, move || {
                        let _ = proxy.send_event(UserEvent::Git);
                    });
                });
            }
            SideDo::View { dir, args } => self.view_git(&dir, &args),
            SideDo::PickRepo(dir) => {
                let base = self.git_target();
                if let Ok(mut g) = self.git_panel.lock() {
                    g.pinned = Some((base, dir));
                }
                self.refresh_git_panel(true);
            }
            SideDo::Rerun { repo, id, failed_only } => {
                self.actions.rerun(repo, id, failed_only);
                self.toast(if failed_only { "Re-running the failed jobs…" } else { "Re-running…" });
            }
            SideDo::CancelRun { repo, id } => {
                self.actions.cancel(repo, id);
                self.toast("Cancelling…");
            }
            SideDo::A32 { id, verb, name, jobs } => {
                // Stopping or restarting kills what runs there: ask for a second click.
                let confirmed = self.a32_confirm.take().is_some_and(|(i, v, at)| i == id && v == verb && at.elapsed() < Duration::from_secs(4));
                if matches!(verb, "stop" | "restart") && jobs > 0 && !confirmed {
                    self.a32_confirm = Some((id, verb, Instant::now()));
                    self.toast(format!("{name} has {jobs} running job{}: click {} again to {verb} it", if jobs == 1 { "" } else { "s" }, capitalize(verb)));
                    return;
                }
                self.a32.lifecycle(id, verb);
                self.toast(format!("{}: {name}…", capitalize(verb)));
            }
            SideDo::VaultOpen(path) => self.secrets.open(path),
            SideDo::VaultLogin => {
                let Some(state) = self.state.as_mut() else { return };
                state.commands = Some(PaletteState { prompt: Some(Prompt::VaultToken), ..PaletteState::default() });
                state.window.request_redraw();
            }
            SideDo::SecretCopy(which) => self.secrets.fetch(which, crate::vault::Use::Copy),
            SideDo::SecretEnv(which) => {
                let lp_name = match &which {
                    crate::vault::Which::LastPass { id, .. } => self.secrets.lastpass_name(id),
                    _ => None,
                };
                let name = which.env_name(lp_name.as_deref());
                self.secret_env = Some(which);
                let Some(state) = self.state.as_mut() else { return };
                state.commands = Some(PaletteState { prompt: Some(Prompt::EnvName), query: name, ..PaletteState::default() });
                state.window.request_redraw();
            }
            SideDo::LpFolder(f) => self.secrets.folder(f),
            SideDo::LpSelect(id) => self.secrets.select(id),
            SideDo::ToggleHost(host) => {
                if !self.runner_hosts_open.remove(&host) {
                    self.runner_hosts_open.insert(host);
                }
                if let Some(state) = self.state.as_ref() {
                    state.window.request_redraw();
                }
            }
            SideDo::TypeInNewTab(text) => {
                let i = self.wsl_profile_index();
                if let Some(profile) = self.profiles.get(i).cloned() {
                    self.open_with(profile, text, None);
                }
            }
            SideDo::A32Shell(id) => self.open_a32(&id, "shell"),
            SideDo::A32Chat(id) => self.open_a32(&id, "chat"),
            SideDo::Unpin => {
                if let Ok(mut g) = self.git_panel.lock() {
                    g.pinned = None;
                }
                self.refresh_git_panel(true);
            }
            SideDo::Commit(git) => {
                let Some(state) = self.state.as_mut() else { return };
                state.commands = Some(PaletteState { prompt: Some(Prompt::Commit), git, ..PaletteState::default() });
                state.window.request_redraw();
            }
        }
    }

    fn open_theme_builder(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let name = self.config.theme.name.clone();
        let mut tb = ThemeBuilder::new(&name, self.config.theme.resolve());
        let visible = state.renderer.layout().theme_builder_rects(tb.names.len()).theme_rows.len();
        tb.keep_visible(visible);
        state.theme_builder = Some(tb);
        state.theme_discard_warned = false;
        state.commands = None;
        state.window.request_redraw();
    }

    /// Close the builder, going back to the configured theme.
    fn close_theme_builder(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        state.theme_builder = None;
        state.renderer.set_theme(&self.config.theme.resolve());
        state.window.request_redraw();
    }

    /// Save the builder's theme under `name`, and use it.
    fn save_built_theme(&mut self, name: &str) {
        let Some(state) = self.state.as_mut() else { return };
        let Some(tb) = state.theme_builder.as_mut() else { return };
        match nterm_config::themes::save_custom(name, &tb.theme) {
            Ok(saved) => {
                tb.names = nterm_config::themes::all_names();
                tb.selected = tb.names.iter().position(|n| *n == saved).unwrap_or(0);
                tb.base = saved.clone();
                tb.original = tb.theme.clone();
                tb.input = None;
                // Back to the list, so ↑/↓ try themes again.
                tb.focus = TbFocus::Themes;
                self.config.theme.name = saved.clone();
                if let Err(e) = Config::save_theme_name(&saved) {
                    log::warn!("could not save the theme choice: {e:#}");
                }
                self.toast(format!("Saved theme {saved} and switched to it"));
            }
            Err(e) => self.toast(format!("Couldn't save: {e}")),
        }
    }

    fn handle_theme_key(&mut self, event_loop: &ActiveEventLoop, event: &KeyEvent) {
        let Some(state) = self.state.as_mut() else { return };
        let mods = state.modifiers;
        let visible = state.theme_builder.as_ref().map_or(0, |tb| state.renderer.layout().theme_builder_rects(tb.names.len()).theme_rows.len());
        let Some(tb) = state.theme_builder.as_mut() else { return };
        let key = &event.logical_key;
        let text = event.text.as_deref().filter(|t| !t.chars().any(char::is_control)).filter(|_| !mods.control_key());
        let phys = input::physical_char(event.physical_key);
        state.window.request_redraw();

        // Typing a hex value or a name.
        if let Some(input) = tb.input.as_mut() {
            let buf = match input {
                TbInput::Hex(t) | TbInput::Name(t) => t,
            };
            match key {
                Key::Named(NamedKey::Escape) => tb.input = None,
                Key::Named(NamedKey::Backspace) => {
                    buf.pop();
                }
                Key::Named(NamedKey::Enter) => match tb.input.take() {
                    Some(TbInput::Hex(t)) => {
                        if !tb.set_hex(&t) {
                            self.toast("That's not a color: use #rrggbb");
                        }
                    }
                    Some(TbInput::Name(n)) => self.save_built_theme(&n),
                    None => {}
                },
                _ if mods.control_key() && phys == Some('v') => {
                    if let Some(t) = state.clipboard.as_mut().and_then(|cb| cb.get_text().ok()) {
                        buf.push_str(t.lines().next().unwrap_or_default().trim());
                    }
                }
                _ => {
                    if let Some(t) = text {
                        buf.push_str(t);
                    }
                }
            }
            return;
        }

        if mods.control_key() && phys == Some('s') {
            tb.input = Some(TbInput::Name(tb.suggested_name()));
            return;
        }
        if let Key::Named(NamedKey::Escape) = key {
            if tb.dirty() && !state.theme_discard_warned {
                state.theme_discard_warned = true;
                self.toast("Unsaved changes: Esc again to discard them, Ctrl+S to save");
                return;
            }
            self.close_theme_builder();
            return;
        }
        if mods.control_key() && mods.shift_key() && phys == Some(',') {
            self.close_theme_builder();
            return;
        }
        if let Key::Named(NamedKey::Tab) = key {
            tb.focus = match (tb.focus, mods.shift_key()) {
                (TbFocus::Themes, false) | (TbFocus::Sliders, true) => TbFocus::Colors,
                (TbFocus::Colors, false) | (TbFocus::Themes, true) => TbFocus::Sliders,
                (TbFocus::Sliders, false) | (TbFocus::Colors, true) => TbFocus::Themes,
            };
            return;
        }
        if text == Some("#") && tb.focus != TbFocus::Themes {
            tb.input = Some(TbInput::Hex("#".into()));
            return;
        }
        let step = if mods.shift_key() { 10.0 } else { 1.0 };
        match tb.focus {
            TbFocus::Themes => match key {
                Key::Named(NamedKey::ArrowUp) => tb.move_theme(-1, visible, &self.config.theme),
                Key::Named(NamedKey::ArrowDown) => tb.move_theme(1, visible, &self.config.theme),
                Key::Named(NamedKey::PageUp) => tb.move_theme(-(visible as isize), visible, &self.config.theme),
                Key::Named(NamedKey::PageDown) => tb.move_theme(visible as isize, visible, &self.config.theme),
                Key::Named(NamedKey::Enter) => {
                    if tb.dirty() {
                        tb.input = Some(TbInput::Name(tb.suggested_name()));
                    } else {
                        let name = tb.base.clone();
                        self.close_theme_builder();
                        self.run_action(event_loop, Action::SetTheme(name));
                        return;
                    }
                }
                _ => {}
            },
            TbFocus::Colors => match key {
                Key::Named(NamedKey::ArrowLeft) => tb.move_slot(-1, 0),
                Key::Named(NamedKey::ArrowRight) => tb.move_slot(1, 0),
                Key::Named(NamedKey::ArrowUp) => tb.move_slot(0, -1),
                Key::Named(NamedKey::ArrowDown) => tb.move_slot(0, 1),
                Key::Named(NamedKey::Backspace | NamedKey::Delete) => tb.reset_slot(),
                Key::Named(NamedKey::Enter) => tb.focus = TbFocus::Sliders,
                _ => {}
            },
            TbFocus::Sliders => match key {
                Key::Named(NamedKey::ArrowUp) => tb.channel = tb.channel.saturating_sub(1),
                Key::Named(NamedKey::ArrowDown) => tb.channel = (tb.channel + 1).min(2),
                Key::Named(NamedKey::ArrowLeft) => tb.adjust(tb.channel, -step * if tb.channel == 0 { 2.0 } else { 1.0 }),
                Key::Named(NamedKey::ArrowRight) => tb.adjust(tb.channel, step * if tb.channel == 0 { 2.0 } else { 1.0 }),
                Key::Named(NamedKey::Backspace | NamedKey::Delete) => tb.reset_slot(),
                Key::Named(NamedKey::Enter) => tb.focus = TbFocus::Colors,
                _ => {}
            },
        }
        state.theme_discard_warned = false;
    }

    /// Clicks in the theme builder; true if the click was in its panel.
    fn theme_builder_click(&mut self, event_loop: &ActiveEventLoop, pressed: bool) -> bool {
        let Some(state) = self.state.as_mut() else { return false };
        let (x, y) = (state.mouse.x as f32, state.mouse.y as f32);
        let layout = state.renderer.layout();
        let Some(tb) = state.theme_builder.as_mut() else { return false };
        if !pressed {
            return tb.dragging.take().is_some();
        }
        let r = layout.theme_builder_rects(tb.names.len());
        if !r.panel.contains(x, y) {
            return false;
        }
        state.window.request_redraw();
        if let Some(i) = r.theme_rows.iter().position(|row| row.contains(x, y)) {
            let index = tb.scroll + i;
            let double = state.last_tab_click.is_some_and(|(t, j)| j == usize::MAX - index && t.elapsed() < Duration::from_millis(400));
            state.last_tab_click = Some((Instant::now(), usize::MAX - index));
            tb.focus = TbFocus::Themes;
            if index != tb.selected {
                tb.selected = index;
                tb.load_selected(&self.config.theme);
            } else if double && !tb.dirty() {
                let name = tb.base.clone();
                self.close_theme_builder();
                self.run_action(event_loop, Action::SetTheme(name));
            }
            return true;
        }
        if let Some(i) = r.chips.iter().position(|c| c.contains(x, y)) {
            tb.select_slot(i);
            tb.focus = TbFocus::Colors;
            return true;
        }
        if let Some(k) = r.sliders.iter().position(|sl| sl.contains(x, y)) {
            tb.focus = TbFocus::Sliders;
            tb.channel = k;
            tb.dragging = Some(k);
            Self::drag_theme_slider(state, x);
        }
        true
    }

    /// Set the dragged slider from the mouse's x.
    fn drag_theme_slider(state: &mut WindowState, x: f32) {
        let layout = state.renderer.layout();
        let Some(tb) = state.theme_builder.as_mut() else { return };
        let Some(k) = tb.dragging else { return };
        let r = layout.theme_builder_rects(tb.names.len());
        let sl = r.sliders[k];
        // Matches the bar painted between the label and the value.
        let label_w = layout.cell_w * 11.0;
        let vw = layout.cell_w * 5.0;
        let bar_x = sl.x + label_w;
        let bar_w = sl.w - label_w - vw - layout.cell_w * 1.5;
        tb.set_channel(k, (x - bar_x) / bar_w.max(1.0));
        state.window.request_redraw();
    }

    /// Label what's on the focused pane's screen.
    fn start_quick(&mut self, mode: QuickMode) {
        let Some(state) = self.state.as_mut() else { return };
        let Some(g) = Self::focused_geom(state) else { return };
        let Some(tab) = state.tabs.get(state.active) else { return };
        let pane = tab.pane();
        let posix = posix_paths(&pane.profile);
        let distro = wsl_distro(&pane.profile);
        let cwd = pane.signals.lock().cwd.clone();
        let hints = {
            let term = pane.term.lock();
            crate::quickselect::find(&term, g.lines, |kind, text| match mode {
                QuickMode::Copy => true,
                QuickMode::Open => match kind {
                    crate::quickselect::Kind::Url => true,
                    crate::quickselect::Kind::Path => {
                        let refs = crate::links::find_paths(&text.chars().collect::<Vec<_>>());
                        refs.first().is_some_and(|(_, _, f)| crate::links::resolve_file(f, cwd.as_deref(), posix, distro.as_deref()).is_some())
                    }
                    _ => false,
                },
            })
        };
        if hints.is_empty() {
            self.toast(if mode == QuickMode::Open { "No links or files on screen" } else { "Nothing to pick on screen" });
            return;
        }
        state.link = None;
        state.quick = Some(QuickSelect { mode, hints, typed: String::new() });
        state.window.request_redraw();
    }

    fn handle_quick_key(&mut self, event: &KeyEvent) {
        let Some(state) = self.state.as_mut() else { return };
        let Some(quick) = state.quick.as_mut() else { return };
        let shift = state.modifiers.shift_key();
        let picked = match &event.logical_key {
            Key::Named(NamedKey::Backspace) => {
                quick.typed.pop();
                None
            }
            Key::Named(NamedKey::Shift | NamedKey::Control | NamedKey::Alt | NamedKey::Super) => None,
            _ => match event.text.as_deref().and_then(|t| t.chars().next()).filter(|c| c.is_ascii_alphabetic()) {
                Some(c) => match quick.type_char(c) {
                    Pick::Chosen(i) => Some((quick.mode, quick.hints[i].clone())),
                    Pick::More | Pick::Miss => None,
                },
                // Escape, or anything else, leaves.
                None => {
                    state.quick = None;
                    None
                }
            },
        };
        state.window.request_redraw();
        let Some((mode, hint)) = picked else { return };
        state.quick = None;
        match mode {
            QuickMode::Copy if shift => self.paste_text(&hint.text, None),
            QuickMode::Copy => {
                if let Some(cb) = state.clipboard.as_mut() {
                    let _ = cb.set_text(hint.text.clone());
                }
                self.toast(format!("Copied {}", middle_truncate(&hint.text, 60)));
            }
            QuickMode::Open => {
                if hint.kind == crate::quickselect::Kind::Url {
                    open_url(&hint.text);
                    self.toast(format!("Opening {}", middle_truncate(&hint.text, 60)));
                } else {
                    let Some(tab) = state.tabs.get(state.active) else { return };
                    let pane = tab.pane();
                    let cwd = pane.signals.lock().cwd.clone();
                    let file = crate::links::find_paths(&hint.text.chars().collect::<Vec<_>>()).into_iter().next().map(|(_, _, f)| f);
                    let target = file.as_ref().and_then(|f| {
                        let found = crate::links::resolve_file(f, cwd.as_deref(), posix_paths(&pane.profile), wsl_distro(&pane.profile).as_deref())?;
                        Some(FileTarget { line: f.line, col: f.col, ..found })
                    });
                    if let Some(t) = target {
                        self.open_file(&t);
                        self.toast(format!("Opening {}", middle_truncate(&hint.text, 60)));
                    }
                }
            }
        }
    }

    fn start_copy_mode(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let Some(tab) = state.tabs.get(state.active) else { return };
        let mut term = tab.pane().term.lock();
        term.selection = None;
        state.copy_mode = Some(CopyMode::new(&term));
        drop(term);
        state.link = None;
        state.window.request_redraw();
    }

    fn handle_copy_mode_key(&mut self, event: &KeyEvent) {
        let Some(state) = self.state.as_mut() else { return };
        let mods = state.modifiers;
        let Some(tab) = state.tabs.get(state.active) else { return };
        let Some(cm) = state.copy_mode.as_mut() else { return };
        let mut term = tab.pane().term.lock();
        let ch = event.text.as_deref().and_then(|t| t.chars().next()).filter(|c| !c.is_control());
        let phys = input::physical_char(event.physical_key);
        let ctrl = mods.control_key();
        let motion = match (&event.logical_key, ch) {
            (Key::Named(NamedKey::ArrowLeft), _) | (_, Some('h')) => Some(Motion::Left),
            (Key::Named(NamedKey::ArrowRight), _) | (_, Some('l')) => Some(Motion::Right),
            (Key::Named(NamedKey::ArrowUp), _) | (_, Some('k')) => Some(Motion::Up),
            (Key::Named(NamedKey::ArrowDown), _) | (_, Some('j')) => Some(Motion::Down),
            (Key::Named(NamedKey::Home), _) if ctrl => Some(Motion::Top),
            (Key::Named(NamedKey::End), _) if ctrl => Some(Motion::Bottom),
            (Key::Named(NamedKey::Home), _) | (_, Some('0')) => Some(Motion::LineStart),
            (Key::Named(NamedKey::End), _) | (_, Some('$')) => Some(Motion::LineEnd),
            (_, Some('^')) => Some(Motion::FirstNonBlank),
            (Key::Named(NamedKey::PageUp), _) => Some(Motion::PageUp),
            (Key::Named(NamedKey::PageDown), _) => Some(Motion::PageDown),
            _ if ctrl && phys == Some('u') => Some(Motion::HalfUp),
            _ if ctrl && phys == Some('d') => Some(Motion::HalfDown),
            (_, Some('w')) => Some(Motion::WordNext),
            (_, Some('b')) => Some(Motion::WordPrev),
            (_, Some('e')) => Some(Motion::WordEnd),
            (_, Some('g')) => Some(Motion::Top),
            (_, Some('G')) => Some(Motion::Bottom),
            (_, Some('[')) | (_, Some('{')) => Some(Motion::PrevPrompt),
            (_, Some(']')) | (_, Some('}')) => Some(Motion::NextPrompt),
            _ => None,
        };
        if let Some(m) = motion {
            // Shift+arrows select as they go.
            if mods.shift_key() && matches!(event.logical_key, Key::Named(NamedKey::ArrowLeft | NamedKey::ArrowRight | NamedKey::ArrowUp | NamedKey::ArrowDown | NamedKey::Home | NamedKey::End)) {
                cm.ensure_selection();
            }
            cm.motion(&mut term, m);
            drop(term);
            state.window.request_redraw();
            return;
        }
        let copy = matches!(event.logical_key, Key::Named(NamedKey::Enter)) || ch == Some('y') || (ctrl && phys == Some('c'));
        if copy {
            let text = cm.text(&term);
            term.selection = None;
            drop(term);
            state.copy_mode = None;
            if let Some(text) = text {
                let n = text.lines().count();
                if let Some(cb) = state.clipboard.as_mut() {
                    let _ = cb.set_text(text);
                }
                self.toast(if n > 1 { format!("Copied {n} lines") } else { "Copied".into() });
            }
            if let Some(s) = self.state.as_ref() {
                s.window.request_redraw();
            }
            return;
        }
        match (&event.logical_key, ch) {
            (_, Some('v')) if ctrl || mods.alt_key() => cm.toggle_selection(&mut term, SelectionType::Block),
            _ if ctrl && phys == Some('v') => cm.toggle_selection(&mut term, SelectionType::Block),
            (_, Some('v')) => cm.toggle_selection(&mut term, SelectionType::Simple),
            (_, Some('V')) => cm.toggle_selection(&mut term, SelectionType::Lines),
            (Key::Named(NamedKey::Escape), _) | (_, Some('q')) => {
                term.selection = None;
                drop(term);
                state.copy_mode = None;
            }
            _ if ctrl && mods.shift_key() && phys == Some('m') => {
                term.selection = None;
                drop(term);
                state.copy_mode = None;
            }
            _ => {}
        }
        state.window.request_redraw();
    }

    fn toggle_broadcast(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let Some(tab) = state.tabs.get_mut(state.active) else { return };
        if tab.slots.len() < 2 && !tab.broadcast {
            self.toast("Broadcast types into every pane of a tab: split it first (Ctrl+Shift+D)");
            return;
        }
        tab.broadcast = !tab.broadcast;
        let msg = if tab.broadcast { format!("Typing goes to all {} panes: Ctrl+Shift+B to stop", tab.slots.len()) } else { "Broadcast off".into() };
        self.toast(msg);
    }

    /// Commands typed at prompts in every pane, newest first, for the palette.
    fn show_recent(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let mut recent: Vec<(String, String)> = Vec::new();
        // The active tab's commands come first.
        let order: Vec<usize> = std::iter::once(state.active).chain((0..state.tabs.len()).filter(|&i| i != state.active)).collect();
        let mut any_marks = false;
        for i in order {
            let tab = &state.tabs[i];
            for slot in &tab.slots {
                if slot.pane.signals.lock().prompts == 0 {
                    continue;
                }
                any_marks = true;
                let term = slot.pane.term.lock();
                for (line, _) in crate::marks::prompts(&term).into_iter().rev() {
                    if let Some(cmd) = crate::marks::command_text(&term, line)
                        && !recent.iter().any(|(c, _)| *c == cmd) {
                            recent.push((cmd, tab.title().to_string()));
                        }
                    if recent.len() >= 300 {
                        break;
                    }
                }
            }
        }
        if recent.is_empty() {
            self.toast(if any_marks { "No commands yet" } else { "Recent commands need shell integration: see \"shell integration\" in the palette" });
            return;
        }
        state.commands = Some(PaletteState { query: String::new(), selected: 0, prompt: Some(Prompt::Recent), recent, ..Default::default() });
        state.window.request_redraw();
    }

    /// Write the focused pane's scrollback to a file in Downloads.
    fn save_scrollback(&mut self) {
        let Some(state) = self.state.as_ref() else { return };
        let Some(tab) = state.tabs.get(state.active) else { return };
        let text = {
            let term = tab.pane().term.lock();
            let grid = term.grid();
            term.bounds_to_string(Point::new(grid.topmost_line(), Column(0)), Point::new(grid.bottommost_line(), grid.last_column()))
        };
        let text = text.trim_end().to_string() + "\n";
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(std::path::PathBuf::from).unwrap_or_default();
        let dir = Some(home.join("Downloads")).filter(|d| d.is_dir()).unwrap_or(home);
        let name: String = tab.title().chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).take(40).collect();
        let path = dir.join(format!("nterm-{}-{}.txt", name.trim_matches('-'), chrono::Local::now().format("%Y%m%d-%H%M%S")));
        match std::fs::write(&path, &text) {
            Ok(()) => self.toast(format!("Saved {} lines to {}", text.lines().count(), path.display())),
            Err(e) => self.toast(format!("Couldn't save: {e}")),
        }
    }

    fn toast(&mut self, msg: impl Into<String>) {
        if let Some(state) = self.state.as_mut() {
            state.toast = Some((msg.into(), Instant::now()));
            state.window.request_redraw();
        }
    }

    fn run_action(&mut self, event_loop: &ActiveEventLoop, action: Action) {
        let Some(state) = self.state.as_mut() else { return };
        match action {
            Action::NewTab(i) => self.open_tab(i),
            Action::GoToTab(i) => self.select_tab(i),
            Action::DuplicateTab => self.duplicate_tab(),
            Action::RenameTab => self.start_rename(),
            Action::VaultToken(token) => {
                self.secrets.login(token);
                self.toast("Logging in to Vault…");
            }
            Action::SecretEnv(name) => {
                if let Some(which) = self.secret_env.take() {
                    self.secrets.fetch(which, crate::vault::Use::Env(name));
                }
            }
            Action::NameTab(name) => {
                if let Some(tab) = state.tabs.get_mut(state.active) {
                    tab.name = name;
                }
                self.after_tabs_changed();
            }
            Action::SelectAll => {
                if let Some(tab) = state.tabs.get(state.active) {
                    let mut term = tab.pane().term.lock();
                    let top = term.grid().topmost_line();
                    let bottom = term.grid().bottommost_line();
                    let last = term.grid().last_column();
                    let mut sel = Selection::new(SelectionType::Simple, Point::new(top, Column(0)), Side::Left);
                    sel.update(Point::new(bottom, last), Side::Right);
                    term.selection = Some(sel);
                }
            }
            Action::CloseTab => {
                let i = state.active;
                self.close_tab(event_loop, i);
            }
            Action::NextTab => {
                let i = (state.active + 1) % state.tabs.len();
                self.select_tab(i);
            }
            Action::PrevTab => {
                let n = state.tabs.len();
                let i = (state.active + n - 1) % n;
                self.select_tab(i);
            }
            Action::Search | Action::SearchHistory => {
                let mut search = SearchState::new();
                search.history_mode = action == Action::SearchHistory;
                state.search = Some(search);
            }
            Action::Agents => self.toggle_side(SideTab::Agents),
            Action::GitPanel => self.toggle_side(SideTab::Git),
            Action::CiPanel => self.toggle_side(SideTab::Ci),
            Action::NextAttention => self.next_attention(),
            Action::NewAgent => self.ask_agent_task(),
            Action::StartAgent(task, mode) => self.start_agent(&task, mode.as_deref()),
            Action::OpenGitHub => {
                let repo = state.tabs.get(state.active).and_then(|t| self.git.get(t.pane().id));
                match repo.as_ref().and_then(repo_url) {
                    Some(url) => open_url(&url),
                    None => self.toast("This tab isn't in a GitHub repo"),
                }
            }
            Action::Copy => {
                self.copy();
            }
            Action::Paste => {
                self.paste();
            }
            Action::SplitRight => self.split_pane(Some(Dir::Right)),
            Action::SplitDown => self.split_pane(Some(Dir::Down)),
            Action::SwapPanes => self.swap_panes(),
            Action::ClosePane => {
                let (t, f) = (state.active, state.tabs.get(state.active).map_or(0, |t| t.focus));
                self.close_pane(event_loop, t, f);
            }
            Action::ZoomPane => self.toggle_zoom(),
            Action::ZoomIn | Action::ZoomOut | Action::ZoomReset => {
                let delta = match action {
                    Action::ZoomIn => 1.0,
                    Action::ZoomOut => -1.0,
                    _ => 0.0,
                };
                state.renderer.zoom(delta, self.config.font.size);
                self.relayout();
            }
            Action::Fullscreen => {
                let fs = state.window.fullscreen().is_none().then_some(Fullscreen::Borderless(None));
                state.window.set_fullscreen(fs);
            }
            Action::ClearScrollback => {
                if let Some(tab) = state.tabs.get(state.active) {
                    let mut term = tab.pane().term.lock();
                    term.selection = None;
                    term.grid_mut().clear_history();
                }
                self.toast("Scrollback cleared");
            }
            Action::OpenConfig => {
                let path = Config::path();
                #[cfg(windows)]
                let result = std::process::Command::new("notepad.exe").arg(&path).spawn();
                #[cfg(target_os = "macos")]
                let result = std::process::Command::new("open").arg("-t").arg(&path).spawn();
                #[cfg(not(any(windows, target_os = "macos")))]
                let result = std::process::Command::new("xdg-open").arg(&path).spawn();
                if let Err(e) = result {
                    log::warn!("could not open {}: {e}", path.display());
                }
            }
            Action::InstallClaudeHooks => {
                let distros: Vec<String> = self.profiles.iter().filter_map(wsl_distro).collect();
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    let report = crate::claude::run_installer(false, &distros);
                    log::info!("claude hooks:\n{report}");
                    let summary = if report.contains("failed") {
                        "Claude hooks: something failed, see the log next to config.toml"
                    } else if report.starts_with("No Claude") {
                        "No Claude Code config found"
                    } else {
                        "Claude Code hooks installed. Start claude in a tab"
                    };
                    let _ = proxy.send_event(UserEvent::Toast(summary.into()));
                });
                self.toast("Installing Claude Code hooks…");
            }
            Action::ReplayIntro => state.intro = Some(Instant::now()),
            Action::CopyLastOutput => {
                let text = state.tabs.get(state.active).and_then(|t| {
                    let pane = t.pane();
                    let term = pane.term.lock();
                    let signals = pane.signals.lock();
                    if signals.prompts == 0 {
                        return Some(Err("This shell doesn't mark its prompts: see \"shell integration\" in the palette"));
                    }
                    crate::marks::last_output(&term, &signals).map(Ok)
                });
                match text {
                    Some(Ok(text)) => {
                        let n = text.lines().count();
                        if let Some(cb) = state.clipboard.as_mut() {
                            let _ = cb.set_text(text);
                        }
                        self.toast(format!("Copied {n} line{} of output", if n == 1 { "" } else { "s" }));
                    }
                    Some(Err(msg)) => self.toast(msg),
                    None => self.toast("The last command printed nothing"),
                }
            }
            Action::OpenUrl(url) => open_url(&url),
            Action::OpenFile(target) => self.open_file(&target),
            Action::CopyText(text) => {
                if let Some(cb) = state.clipboard.as_mut() {
                    let _ = cb.set_text(text);
                }
                self.toast("Copied");
            }
            Action::PasteText(text) | Action::TypeText(text) => self.paste_text(&text, None),
            Action::QuickSelect => self.start_quick(QuickMode::Copy),
            Action::QuickOpen => self.start_quick(QuickMode::Open),
            Action::CopyMode => self.start_copy_mode(),
            Action::ToggleBroadcast => self.toggle_broadcast(),
            Action::RecentCommands => self.show_recent(),
            Action::SaveScrollback => self.save_scrollback(),
            Action::ThemeBuilder => self.open_theme_builder(),
            Action::PickTabColor => {
                state.commands = Some(PaletteState { prompt: Some(Prompt::TabColor), ..PaletteState::default() });
            }
            Action::SetTabColor(c) => {
                if let Some(tab) = state.tabs.get_mut(state.active) {
                    tab.color = c;
                }
            }
            Action::ReopenTab => self.reopen_tab(),
            Action::CloseOtherTabs => self.close_other_tabs(event_loop, false),
            Action::CloseTabsRight => self.close_other_tabs(event_loop, true),
            Action::PaneToTab => self.pane_to_tab(),
            Action::ToggleReadOnly => {
                if let Some(tab) = state.tabs.get_mut(state.active) {
                    let slot = &mut tab.slots[tab.focus];
                    slot.read_only = !slot.read_only;
                    let msg = if slot.read_only { "Pane is read-only: typing and pasting are ignored" } else { "Pane is writable again" };
                    self.toast(msg);
                }
            }
            Action::RunCommand(cmd) => {
                // Only here, also while broadcasting: the other panes may be busy,
                // with Claude Code for one. This one may be by now, too.
                if let Some(tab) = state.tabs.get_mut(state.active) {
                    let slot = &mut tab.slots[tab.focus];
                    let waited = slot.waits_to_resume();
                    if !slot.run(&cmd) {
                        self.toast(PANE_BUSY);
                    } else if waited {
                        self.toast(NOT_RESUMED);
                    }
                }
            }
            Action::SetTheme(name) => {
                self.config.theme.name = name.clone();
                state.renderer.set_theme(&self.config.theme.resolve());
                match Config::save_theme_name(&name) {
                    Ok(()) => self.toast(format!("Theme: {name}")),
                    Err(e) => {
                        log::warn!("could not save the theme: {e:#}");
                        self.toast(format!("Theme: {name} (not saved: {e})"));
                    }
                }
            }
        }
        if let Some(s) = self.state.as_ref() {
            s.window.request_redraw();
        }
    }

    /// Show a key combination in the status bar for a moment.
    fn note_keys(&mut self, event: &KeyEvent) {
        let Some(state) = self.state.as_mut().filter(|_| event.state == ElementState::Pressed && self.config.status_bar.keys) else { return };
        if let Some(name) = crate::chord::name(&event.logical_key, input::physical_char(event.physical_key), event.text.as_deref(), state.modifiers) {
            crate::chord::Pressed::note(&mut state.pressed, name, event.repeat, Instant::now());
            state.window.request_redraw();
        }
    }

    /// On macOS, Cmd+key and Cmd+Shift+key do what Ctrl+Shift+key does (Cmd+Shift+P
    /// opens the palette, Cmd+C/V copy and paste, Cmd+T/W/D tabs and splits), plus
    /// the Mac's own Cmd+1–9, Cmd+=/−/0, Cmd+K and Cmd+Shift+[ / ]. A Cmd key nterm
    /// doesn't use never reaches the shell.
    fn handle_key(&mut self, event_loop: &ActiveEventLoop, event: KeyEvent) {
        let cmd = cfg!(target_os = "macos") && self.state.as_ref().is_some_and(|s| s.modifiers.super_key());
        if !cmd || event.state != ElementState::Pressed {
            return self.handle_key_inner(event_loop, event, cmd);
        }
        if self.mac_shortcut(event_loop, &event) {
            return;
        }
        let Some(state) = self.state.as_mut() else { return };
        let saved = state.modifiers;
        state.modifiers = cmd_as_ctrl_shift(saved);
        self.handle_key_inner(event_loop, event, true);
        if let Some(state) = self.state.as_mut() {
            state.modifiers = saved;
        }
    }

    /// The Mac's own Cmd shortcuts; true if `event` was one.
    fn mac_shortcut(&mut self, event_loop: &ActiveEventLoop, event: &KeyEvent) -> bool {
        let Some(state) = self.state.as_mut() else { return false };
        // Typing in a prompt: that handles Cmd+V and friends.
        if state.commands.is_some() {
            return false;
        }
        let shift = state.modifiers.shift_key();
        let n = state.tabs.len().max(1);
        match (input::physical_char(event.physical_key), shift) {
            (Some(d @ '1'..='9'), false) => {
                let i = d as usize - '1' as usize;
                if i < state.tabs.len() {
                    self.select_tab(i);
                }
            }
            (Some('=' | '+'), _) => {
                state.renderer.zoom(1.0, self.config.font.size);
                self.relayout();
            }
            (Some('-'), false) => {
                state.renderer.zoom(-1.0, self.config.font.size);
                self.relayout();
            }
            (Some('0'), false) => {
                state.renderer.zoom(0.0, self.config.font.size);
                self.relayout();
            }
            (Some('['), true) => {
                let i = (state.active + n - 1) % n;
                self.select_tab(i);
            }
            (Some(']'), true) => {
                let i = (state.active + 1) % n;
                self.select_tab(i);
            }
            (Some('k'), false) => self.run_action(event_loop, Action::ClearScrollback),
            _ => return false,
        }
        true
    }

    fn handle_key_inner(&mut self, event_loop: &ActiveEventLoop, event: KeyEvent, cmd: bool) {
        if let Some(state) = self.state.as_mut()
            && still_held(&mut state.closed_by, event.physical_key, event.state == ElementState::Pressed, event.repeat)
        {
            return;
        }
        if event.state != ElementState::Pressed {
            self.key_release(&event);
            return;
        }
        let Some(state) = self.state.as_mut() else { return };
        let mods = state.modifiers;
        let ctrl = mods.control_key();
        let shift = mods.shift_key();
        let alt = mods.alt_key();
        state.blink_epoch = Instant::now();
        state.mark_seen();

        // Any key skips the intro.
        if state.intro.take().is_some() {
            state.window.request_redraw();
            return;
        }

        // The right-click menu has the keyboard while open.
        if let Some(menu) = state.context.as_mut() {
            let n = menu.items.len();
            let enabled = |i: usize| menu.items[i].2.is_some();
            let step = |from: Option<usize>, d: usize| {
                let mut i = from.unwrap_or(if d == 1 { n - 1 } else { 0 });
                for _ in 0..n {
                    i = (i + d) % n;
                    if enabled(i) {
                        return Some(i);
                    }
                }
                None
            };
            match &event.logical_key {
                Key::Named(NamedKey::ArrowDown) => menu.selected = step(menu.selected, 1),
                Key::Named(NamedKey::ArrowUp) => menu.selected = step(menu.selected, n - 1),
                Key::Named(NamedKey::Enter) => {
                    let action = menu.selected.and_then(|i| menu.items[i].2.clone());
                    state.context = None;
                    if let Some(action) = action {
                        self.run_action(event_loop, action);
                    }
                }
                _ => state.context = None,
            }
            if let Some(s) = self.state.as_ref() {
                s.window.request_redraw();
            }
            return;
        }
        if state.theme_builder.is_some() && state.commands.is_none() {
            self.handle_theme_key(event_loop, &event);
            return;
        }
        if ctrl && shift && input::physical_char(event.physical_key) == Some(',') {
            self.open_theme_builder();
            return;
        }
        // Command palette has the keyboard while open.
        if state.commands.is_some() {
            self.handle_palette_key(event_loop, &event);
            return;
        }
        if ctrl && shift && input::physical_char(event.physical_key) == Some('p') {
            state.commands = Some(PaletteState::default());
            state.window.request_redraw();
            return;
        }

        // Agents panel.
        if let Some(selected) = state.agents {
            let n = agent_slots(&state.tabs).len();
            match &event.logical_key {
                Key::Named(NamedKey::Escape) => state.agents = None,
                Key::Named(NamedKey::ArrowDown) if n > 0 => state.agents = Some((selected + 1) % n),
                Key::Named(NamedKey::ArrowUp) if n > 0 => state.agents = Some((selected + n - 1) % n),
                Key::Named(NamedKey::Enter) => {
                    state.agents = None;
                    if let Some(&(i, si)) = agent_slots(&state.tabs).get(selected) {
                        self.select_tab(i);
                        self.focus_slot(si);
                    }
                }
                _ if mods.control_key() && mods.shift_key() && input::physical_char(event.physical_key) == Some('a') => {
                    state.agents = None;
                }
                _ => {}
            }
            if let Some(s) = self.state.as_ref() {
                s.window.request_redraw();
            }
            return;
        }
        if mods.control_key() && mods.shift_key() && input::physical_char(event.physical_key) == Some('a') {
            return self.toggle_side(SideTab::Agents);
        }

        // Search has the keyboard while open.
        if state.search.is_some() {
            self.handle_search_key(&event);
            return;
        }
        if mods.control_key() && mods.shift_key() && input::physical_char(event.physical_key) == Some('f') {
            state.search = Some(SearchState::new());
            state.window.request_redraw();
            return;
        }

        if state.quick.is_some() {
            self.handle_quick_key(&event);
            return;
        }
        if state.copy_mode.is_some() {
            self.handle_copy_mode_key(&event);
            return;
        }

        // Profile menu has the keyboard while open.
        if let Some(menu) = state.menu.as_mut() {
            let n = self.profiles.len();
            match &event.logical_key {
                Key::Named(NamedKey::Escape) => state.menu = None,
                Key::Named(NamedKey::ArrowDown) => menu.selected = (menu.selected + 1) % n,
                Key::Named(NamedKey::ArrowUp) => menu.selected = (menu.selected + n - 1) % n,
                Key::Named(NamedKey::Enter) => {
                    let i = menu.selected;
                    state.menu = None;
                    self.open_tab(i);
                }
                Key::Character(c) => {
                    if let Some(d) = c.chars().next().and_then(|c| c.to_digit(10))
                        && d >= 1 && (d as usize) <= n {
                            state.menu = None;
                            self.open_tab(d as usize - 1);
                        }
                }
                _ => {}
            }
            if let Some(s) = self.state.as_ref() {
                s.window.request_redraw();
            }
            return;
        }

        // Shortcuts match the physical key, so they work on any keyboard layout.
        let key_char = input::physical_char(event.physical_key);

        // App shortcuts.
        if ctrl && shift {
            match (key_char, &event.logical_key) {
                (Some('t'), _) => {
                    let i = self.config.default_profile_index(&self.profiles);
                    self.open_tab(i);
                    return;
                }
                (Some('w'), _) => {
                    let (t, f) = (state.active, state.tabs.get(state.active).map_or(0, |t| t.focus));
                    self.close_pane(event_loop, t, f);
                    return;
                }
                (_, Key::Named(NamedKey::Enter)) => {
                    self.toggle_zoom();
                    return;
                }
                // Hyper's pane keys: D splits right, E splits down, W closes, S swaps.
                (Some('d'), _) => return self.split_pane(Some(Dir::Right)),
                (Some('e'), _) => return self.split_pane(Some(Dir::Down)),
                (Some('s'), _) => return self.swap_panes(),
                (Some('n'), _) => {
                    self.ask_agent_task();
                    return;
                }
                (Some('j'), _) => return self.next_attention(),
                (_, Key::Named(NamedKey::Space)) => return self.start_quick(QuickMode::Copy),
                (Some('o'), _) => return self.start_quick(QuickMode::Open),
                (Some('m'), _) => return self.start_copy_mode(),
                (Some('b'), _) => return self.toggle_broadcast(),
                (Some('h'), _) => return self.show_recent(),
                // Scrollback, Windows Terminal style.
                (_, Key::Named(k @ (NamedKey::Home | NamedKey::End | NamedKey::ArrowUp | NamedKey::ArrowDown))) => {
                    if let Some(t) = state.tabs.get(state.active) {
                        let pane = t.pane();
                        let mut term = pane.term.lock();
                        // With shell integration, ↑/↓ go from prompt to prompt.
                        let marked = pane.signals.lock().prompts > 0 && !term.mode().contains(TermMode::ALT_SCREEN);
                        let scroll = match k {
                            NamedKey::Home => Scroll::Top,
                            NamedKey::End => Scroll::Bottom,
                            NamedKey::ArrowUp if marked => crate::marks::jump(&term, true).unwrap_or(Scroll::Delta(0)),
                            NamedKey::ArrowDown if marked => crate::marks::jump(&term, false).unwrap_or(Scroll::Delta(0)),
                            NamedKey::ArrowUp => Scroll::Delta(1),
                            _ => Scroll::Delta(-1),
                        };
                        term.scroll_display(scroll);
                    }
                    state.scrolled_at = Some(Instant::now());
                    state.window.request_redraw();
                    return;
                }
                (Some('c'), _) => {
                    self.copy();
                    return;
                }
                (Some('g'), _) => return self.toggle_side(SideTab::Git),
                (Some('v'), _) => {
                    self.paste();
                    return;
                }
                (_, Key::Named(NamedKey::Tab)) => {
                    let n = state.tabs.len();
                    let i = (state.active + n - 1) % n;
                    self.select_tab(i);
                    return;
                }
                _ => {}
            }
        }
        if ctrl && !shift && !alt {
            match (&event.logical_key, key_char) {
                (Key::Named(NamedKey::Tab), _) => {
                    let i = (state.active + 1) % state.tabs.len();
                    self.select_tab(i);
                    return;
                }
                (_, Some('=')) | (_, Some('+')) => {
                    state.renderer.zoom(1.0, self.config.font.size);
                    self.relayout();
                    return;
                }
                (_, Some('-')) => {
                    state.renderer.zoom(-1.0, self.config.font.size);
                    self.relayout();
                    return;
                }
                (_, Some('0')) => {
                    state.renderer.zoom(0.0, self.config.font.size);
                    self.relayout();
                    return;
                }
                // Windows convention: Ctrl+C copies when there's a selection, otherwise interrupts.
                (_, Some('c'))
                    if self.copy() => {
                        return;
                    }
                // Ctrl+V pastes text; with no text (an image, say) the app gets the key.
                (_, Some('v'))
                    if self.config.clipboard.ctrl_v_paste && self.paste() => {
                        return;
                    }
                _ => {}
            }
        }
        // Panes: Ctrl+Shift+D / E (Hyper) or Alt+Shift+D / + / - split, Alt+arrows move between them,
        // Alt+Shift+arrows resize (Windows Terminal's keys).
        if alt && !ctrl {
            let split = self.state.as_ref().and_then(|s| s.tabs.get(s.active)).is_some_and(|t| t.slots.len() > 1);
            let toward = match &event.logical_key {
                Key::Named(NamedKey::ArrowLeft) => Some(Toward::Left),
                Key::Named(NamedKey::ArrowRight) => Some(Toward::Right),
                Key::Named(NamedKey::ArrowUp) => Some(Toward::Up),
                Key::Named(NamedKey::ArrowDown) => Some(Toward::Down),
                _ => None,
            };
            if shift {
                match (key_char, toward) {
                    (Some('d'), _) => return self.split_pane(None),
                    (Some('='), _) => return self.split_pane(Some(Dir::Right)),
                    (Some('-'), _) => return self.split_pane(Some(Dir::Down)),
                    (_, Some(t)) if split => return self.resize_pane(t),
                    _ => {}
                }
            } else if let Some(t) = toward.filter(|_| split) {
                return self.move_focus(t);
            }
        }

        if ctrl && alt && !shift
            && let Some(d) = key_char.and_then(|c| c.to_digit(10))
                && d >= 1 {
                    self.select_tab(d as usize - 1);
                    return;
                }
        // Shift+Insert pastes and Ctrl+Insert copies (CUA keys), matched on the physical
        // key so NumLock and layouts don't matter.
        if event.physical_key == PhysicalKey::Code(KeyCode::Insert) || event.logical_key == Key::Named(NamedKey::Insert) {
            if shift && !ctrl && !alt {
                self.paste();
                return;
            }
            if ctrl && !shift && !alt {
                self.copy();
                return;
            }
        }
        let Some(state) = self.state.as_mut() else { return };
        if shift && !ctrl {
            match &event.logical_key {
                Key::Named(NamedKey::PageUp) => {
                    if let Some(t) = state.tabs.get(state.active) {
                        t.pane().scroll(Scroll::PageUp);
                    }
                    state.window.request_redraw();
                    return;
                }
                Key::Named(NamedKey::PageDown) => {
                    if let Some(t) = state.tabs.get(state.active) {
                        t.pane().scroll(Scroll::PageDown);
                    }
                    state.window.request_redraw();
                    return;
                }
                _ => {}
            }
        }
        if let Key::Named(NamedKey::F11) = event.logical_key {
            let fs = state.window.fullscreen().is_none().then_some(Fullscreen::Borderless(None));
            state.window.set_fullscreen(fs);
            return;
        }

        let Some(tab) = state.tabs.get_mut(state.active) else { return };
        if tab.pane().exited {
            // Any key closes a pane whose shell has exited, but not one still held down
            // from before (the q that left a pager), nor the Ctrl of a shortcut.
            if !event.repeat && !is_modifier(&event.logical_key) {
                let (t, f) = (state.active, tab.focus);
                state.closed_by = Some(event.physical_key);
                self.close_pane(event_loop, t, f);
            }
            return;
        }
        if tab.slot().read_only {
            if !is_modifier(&event.logical_key) {
                self.toast("This pane is read-only (right-click to change)");
            }
            return;
        }
        // Cmd combinations are nterm's, never the shell's.
        if cmd {
            return;
        }
        let mode = *tab.pane().term.lock().mode();
        let kind = if event.repeat { input::KeyKind::Repeat } else { input::KeyKind::Press };
        if let Some(bytes) = input::encode_key_event(&event.logical_key, key_char, event.text.as_deref(), mods, mode, kind) {
            {
                let mut term = tab.pane().term.lock();
                term.selection = None;
                term.scroll_display(Scroll::Bottom);
                // Enter at a prompt starts a command: time it (for shells that don't say).
                if bytes == b"\r" && !mode.contains(TermMode::ALT_SCREEN) {
                    for slot in tab.slots.iter().filter(|s| tab.broadcast || s.pane.id == tab.pane().id) {
                        let mut signals = slot.pane.signals.lock();
                        if signals.at_prompt() && signals.command_started.is_none() {
                            signals.command_started = Some(Instant::now());
                        }
                    }
                }
            }
            if tab.write_input(bytes) {
                self.toast(NOT_RESUMED);
            }
        }
    }

    /// Key releases, for programs that asked for them (kitty keyboard protocol).
    fn key_release(&mut self, event: &KeyEvent) {
        let Some(state) = self.state.as_ref() else { return };
        if cfg!(target_os = "macos") && state.modifiers.super_key() {
            return;
        }
        let busy = state.commands.is_some() || state.search.is_some() || state.menu.is_some() || state.agents.is_some() || state.context.is_some() || state.quick.is_some() || state.copy_mode.is_some();
        let Some(tab) = state.tabs.get(state.active).filter(|_| !busy) else { return };
        let mode = *tab.pane().term.lock().mode();
        if !mode.contains(TermMode::REPORT_EVENT_TYPES) {
            return;
        }
        let key_char = input::physical_char(event.physical_key);
        if let Some(bytes) = input::encode_key_event(&event.logical_key, key_char, None, state.modifiers, mode, input::KeyKind::Release) {
            tab.write_release(bytes);
        }
    }

    /// The focused pane's geometry in the active tab.
    fn focused_geom(state: &WindowState) -> Option<PaneGeom> {
        let tab = state.tabs.get(state.active)?;
        tab_geometry(&state.renderer.layout(), tab).0.into_iter().find(|g| g.slot == tab.focus)
    }

    /// The pane under a point, in the active tab.
    fn geom_at(state: &WindowState, x: f32, y: f32) -> Option<PaneGeom> {
        let tab = state.tabs.get(state.active)?;
        tab_geometry(&state.renderer.layout(), tab).0.into_iter().find(|g| g.area.contains(x, y))
    }

    /// The split divider under a point, if any.
    fn divider_at(state: &WindowState, x: f32, y: f32) -> Option<Divider> {
        let tab = state.tabs.get(state.active)?;
        let layout = state.renderer.layout();
        let pad = 2.0 * layout.scale;
        tab_geometry(&layout, tab)
            .1
            .into_iter()
            .find(|d| Rect { x: d.rect.x - pad, y: d.rect.y - pad, w: d.rect.w + 2.0 * pad, h: d.rect.h + 2.0 * pad }.contains(x, y))
    }

    /// Cell under the mouse in a pane: (column, line, right half of the cell).
    fn cell_in(state: &WindowState, g: &PaneGeom) -> (usize, usize, bool) {
        let layout = state.renderer.layout();
        let cx = ((state.mouse.x as f32 - g.grid.x) / layout.cell_w).max(0.0);
        let col = (cx.floor() as usize).min(g.cols.saturating_sub(1));
        let line = (((state.mouse.y as f32 - g.grid.y) / layout.cell_h).max(0.0).floor() as usize).min(g.lines.saturating_sub(1));
        (col, line, cx.fract() >= 0.5)
    }

    /// The grid point under the mouse in the focused pane.
    fn grid_point(state: &WindowState) -> (Point, Side, usize, usize) {
        let Some(g) = Self::focused_geom(state) else { return (Point::new(Line(0), Column(0)), Side::Left, 0, 0) };
        let (col, line, right) = Self::cell_in(state, &g);
        let offset = state.tabs.get(state.active).map_or(0, |t| t.pane().term.lock().grid().display_offset());
        let point = Point::new(Line(line as i32 - offset as i32), Column(col));
        (point, if right { Side::Right } else { Side::Left }, col, line)
    }

    fn mouse_mode(state: &WindowState) -> Option<TermMode> {
        let tab = state.tabs.get(state.active)?;
        let mode = *tab.pane().term.lock().mode();
        // Shift forces local selection, like xterm.
        (mode.intersects(TermMode::MOUSE_MODE) && !state.modifiers.shift_key()).then_some(mode)
    }

    fn handle_mouse_button(&mut self, event_loop: &ActiveEventLoop, button: MouseButton, pressed: bool) {
        let Some(state) = self.state.as_mut() else { return };
        let layout = state.renderer.layout();
        let (x, y) = (state.mouse.x as f32, state.mouse.y as f32);
        if pressed {
            state.mark_seen();
        }

        if pressed && state.intro.take().is_some() {
            state.window.request_redraw();
            return;
        }
        if !pressed && button == MouseButton::Left && (state.drag.take().is_some() | state.tab_drag.take().is_some() | state.scroll_drag.take().is_some()) {
            return;
        }
        if state.context.is_some() {
            self.context_menu_click(event_loop, pressed);
            return;
        }
        if pressed && button == MouseButton::Left && state.side.is_some() {
            match Self::over_side(state, &layout, x, y) {
                Over::Nothing if self.side_click(event_loop) => return,
                // The search doesn't take clicks, and what it hides mustn't either.
                Over::Search if layout.side.contains(x, y) => return,
                _ => {}
            }
        }
        let Some(state) = self.state.as_mut() else { return };
        // Outside the theme builder's panel, the terminal works as usual.
        if state.theme_builder.is_some() && state.commands.is_none() && button == MouseButton::Left && self.theme_builder_click(event_loop, pressed) {
            return;
        }
        let Some(state) = self.state.as_mut() else { return };
        if state.commands.is_some() || state.agents.is_some() {
            if pressed {
                state.commands = None;
                state.agents = None;
                state.window.request_redraw();
            }
            return;
        }

        // Profile menu.
        if state.menu.is_some() {
            if pressed && button == MouseButton::Left {
                let (frame, rows) = layout.menu_rects(self.profiles.len());
                let hit = rows.iter().position(|r| r.contains(x, y));
                state.menu = None;
                if let Some(i) = hit {
                    self.open_tab(i);
                } else if frame.contains(x, y) {
                    state.menu = Some(Menu { selected: 0 });
                }
                if let Some(s) = self.state.as_ref() {
                    s.window.request_redraw();
                }
            }
            return;
        }

        // Window edges resize the frameless window.
        if pressed && button == MouseButton::Left
            && let Some(dir) = resize_direction(&state.window, x, y, layout.scale) {
                state.pace.timer_stops();
                // For output still waiting for the timer.
                state.window.request_redraw();
                let _ = state.window.drag_resize_window(dir);
                return;
            }

        // The theme name in the status bar opens the theme builder, the sessions that
        // want you bring you to the next one.
        if pressed && button == MouseButton::Left {
            let mut badges = vec![theme_segment(&self.config.theme.name)];
            let (all, here) = Self::attention(state);
            badges.extend(crate::claude::attention_badge(&all, here).map(|(text, _)| text));
            match right_badge_at(layout.status, layout.scale, layout.cell_w, &badges, x, y) {
                Some(0) if state.theme_builder.is_some() => return self.close_theme_builder(),
                Some(0) => return self.open_theme_builder(),
                Some(_) => return self.next_attention(),
                None => {}
            }
        }
        let Some(state) = self.state.as_mut() else { return };

        // Title bar: tabs, buttons, window controls.
        let hit = layout.hit(x, y, state.tabs.len());
        if !matches!(hit, Hit::Grid | Hit::Status) {
            if !pressed {
                return;
            }
            match (hit, button) {
                (Hit::NewTab, MouseButton::Left) => {
                    let i = self.config.default_profile_index(&self.profiles);
                    self.open_tab(i);
                }
                (Hit::Tab(i) | Hit::TabClose(i), MouseButton::Right) => {
                    self.select_tab(i);
                    self.open_tab_menu(x, y);
                }
                (Hit::ProfileMenu, _) | (Hit::NewTab, MouseButton::Right) => {
                    state.menu = Some(Menu { selected: self.config.default_profile_index(&self.profiles) });
                    state.window.request_redraw();
                }
                (Hit::TabClose(i), MouseButton::Left) | (Hit::Tab(i) | Hit::TabClose(i), MouseButton::Middle) => {
                    self.close_tab(event_loop, i)
                }
                (Hit::Tab(i), MouseButton::Left) => {
                    let now = Instant::now();
                    let double = state.last_tab_click.is_some_and(|(t, j)| j == i && now - t < Duration::from_millis(400));
                    state.last_tab_click = Some((now, i));
                    state.tab_drag = Some(i);
                    self.select_tab(i);
                    if double {
                        self.start_rename();
                    }
                }
                (Hit::Minimize, MouseButton::Left) => state.window.set_minimized(true),
                (Hit::Maximize, MouseButton::Left) => state.window.set_maximized(!state.window.is_maximized()),
                (Hit::Close, MouseButton::Left) => {
                    self.save_session(false);
                    event_loop.exit();
                }
                (Hit::TitleBar, MouseButton::Left) => {
                    let now = Instant::now();
                    let double = state.last_title_click.is_some_and(|t| now - t < Duration::from_millis(400));
                    state.last_title_click = Some(now);
                    if double {
                        state.window.set_maximized(!state.window.is_maximized());
                    } else {
                        state.pace.timer_stops();
                        state.window.request_redraw();
                        let _ = state.window.drag_window();
                    }
                }
                _ => {}
            }
            return;
        }

        // The scrollbar and the sticky command header.
        if pressed && button == MouseButton::Left
            && let Some(g) = Self::geom_at(state, x, y) {
                let s = layout.scale;
                let track = scrollbar_track(&layout, &g);
                let scrolled = state.scrolled_at.is_some_and(|t| t.elapsed() < Duration::from_millis(1400));
                let slot = state.tabs.get(state.active).and_then(|t| t.slots.get(g.slot));
                let (offset, history) = slot.map_or((0, 0), |s| {
                    let term = s.pane.term.lock();
                    (term.grid().display_offset(), term.grid().history_size())
                });
                if history > 0 && (offset > 0 || scrolled || state.search.is_some()) && x >= track.x - 6.0 * s && x <= track.x + track.w + 6.0 * s && y >= track.y && y <= track.y + track.h {
                    state.scroll_drag = Some(g.slot);
                    Self::scroll_to(state, g.slot, y);
                    return;
                }
                if offset > 0 && y >= g.grid.y - 4.0 * s && y < g.grid.y + layout.cell_h
                    && let Some(slot) = slot {
                        let mut term = slot.pane.term.lock();
                        let header = crate::marks::header(&term, &slot.pane.signals.lock());
                        if let Some(h) = header {
                            // Bring the command's prompt to the top.
                            term.scroll_display(Scroll::Delta(-h.line.0 - offset as i32));
                            drop(term);
                            state.window.request_redraw();
                            return;
                        }
                    }
            }

        // Split panes: drag a divider, or click a pane to give it the keyboard.
        if pressed && button == MouseButton::Left
            && let Some(d) = Self::divider_at(state, x, y) {
                state.drag = Some(d);
                return;
            }
        if pressed
            && let Some(g) = Self::geom_at(state, x, y)
            && state.tabs.get(state.active).is_some_and(|t| t.focus != g.slot) {
                self.focus_slot(g.slot);
                return;
            }

        // Ctrl+click opens links, even in apps that take the mouse.
        if pressed && button == MouseButton::Left && state.modifiers.control_key()
            && let Some(link) = state.link.clone() {
                match &link.file {
                    Some(target) => self.open_file(target),
                    None => open_url(&link.url),
                }
                let short: String = link.url.chars().take(60).collect();
                self.toast(format!("Opening {short}{}", if link.url.chars().count() > 60 { "…" } else { "" }));
                return;
            }

        if let Some(mode) = Self::mouse_mode(state) {
            let (_, _, col, line) = Self::grid_point(state);
            let b = match button {
                MouseButton::Left => TermButton::Left,
                MouseButton::Middle => TermButton::Middle,
                MouseButton::Right => TermButton::Right,
                _ => return,
            };
            if let Some(bytes) = input::mouse_report(b, pressed, false, col, line, state.modifiers, mode)
                && let Some(tab) = state.tabs.get(state.active) {
                    tab.pane().write(bytes);
                }
            return;
        }

        match (button, pressed) {
            (MouseButton::Left, true) => {
                let (point, side, _, _) = Self::grid_point(state);
                let now = Instant::now();
                let clicks = match state.last_click {
                    Some((t, p, n)) if p == point && now - t < Duration::from_millis(400) => n % 3 + 1,
                    _ => 1,
                };
                state.last_click = Some((now, point, clicks));
                let ty = match clicks {
                    2 => SelectionType::Semantic,
                    3 => SelectionType::Lines,
                    _ if state.modifiers.alt_key() => SelectionType::Block,
                    _ => SelectionType::Simple,
                };
                if let Some(tab) = state.tabs.get(state.active) {
                    let mut term = tab.pane().term.lock();
                    // Double-clicking a URL or path selects all of it (iTerm2's smart selection).
                    let smart = (clicks == 2)
                        .then(|| crate::links::link_at(&term, point).filter(|l| !l.url.starts_with("nterm:")).map(|l| (l.start, l.end)).or_else(|| crate::links::path_at(&term, point).map(|(a, b, _)| (a, b))))
                        .flatten();
                    // Shift+click extends the selection there is.
                    match (term.selection.as_mut(), smart) {
                        (_, Some((a, b))) => {
                            let mut sel = Selection::new(SelectionType::Simple, a, Side::Left);
                            sel.update(b, Side::Right);
                            term.selection = Some(sel);
                        }
                        (Some(sel), None) if clicks == 1 && state.modifiers.shift_key() => sel.update(point, side),
                        _ => term.selection = Some(Selection::new(ty, point, side)),
                    }
                }
                state.selecting = true;
                state.window.request_redraw();
            }
            (MouseButton::Left, false) => {
                let was = std::mem::replace(&mut state.selecting, false);
                if was && self.config.clipboard.copy_on_select {
                    self.copy_selection(false);
                }
            }
            (MouseButton::Right, true) if self.config.clipboard.right_click == "copy-paste" => {
                // Copy if there's a selection, else paste (Windows console behavior).
                if !self.copy() {
                    self.paste();
                }
            }
            (MouseButton::Right, true) => self.open_context_menu(x, y),
            (MouseButton::Middle, true) => {
                self.paste();
            }
            _ => {}
        }
    }

    fn handle_mouse_move(&mut self, pos: PhysicalPosition<f64>) {
        let Some(state) = self.state.as_mut() else { return };
        state.mouse = pos;
        let layout = state.renderer.layout();
        let (x, y) = (pos.x as f32, pos.y as f32);

        let hover = Some(layout.hit(x, y, state.tabs.len())).filter(|h| !matches!(h, Hit::Grid | Hit::Status));
        if hover != state.hover {
            state.hover = hover;
            state.window.request_redraw();
        }
        if let Some(menu) = state.context.as_mut() {
            let (_, rows) = layout.context_menu_rects(menu.x, menu.y, menu.items.len());
            let hover = rows.iter().position(|r| r.contains(x, y));
            if hover != menu.selected {
                menu.selected = hover;
                state.window.request_redraw();
            }
            if state.cursor_icon != CursorIcon::Default {
                state.cursor_icon = CursorIcon::Default;
                state.window.set_cursor(CursorIcon::Default);
            }
            return;
        }
        if let Some(from) = state.tab_drag {
            if let Hit::Tab(to) | Hit::TabClose(to) = layout.hit(x, y, state.tabs.len())
                && to != from {
                    state.tab_drag = Some(to);
                    self.move_tab(from, to);
                }
            return;
        }
        if let Some(slot) = state.scroll_drag {
            Self::scroll_to(state, slot, y);
            return;
        }
        if state.theme_builder.as_ref().is_some_and(|tb| tb.dragging.is_some()) {
            Self::drag_theme_slider(state, x);
            return;
        }
        // Hovering the side panel highlights what a click would do.
        let layout_now = state.renderer.layout();
        if state.side.is_some() && layout_now.side.contains(x, y) {
            let open = Self::over_side(state, &layout_now, x, y) == Over::Nothing;
            let hover = self.side_view().filter(|_| open).and_then(|(_, view)| layout_now.side_panel_items(&view).into_iter().find(|(r, _)| r.contains(x, y)).map(|(_, h)| h));
            let Some(state) = self.state.as_mut() else { return };
            let Some(side) = state.side.as_mut() else { return };
            if hover != side.hover {
                side.hover = hover;
                state.window.request_redraw();
            }
            state.window.set_cursor(winit::window::CursorIcon::Default);
            return;
        }
        if let Some(side) = state.side.as_mut().filter(|s| s.hover.is_some()) {
            side.hover = None;
            state.window.request_redraw();
        }
        if let Some(d) = state.drag.clone() {
            let ratio = match d.dir {
                Dir::Right => (x - d.span.x) / d.span.w.max(1.0),
                Dir::Down => (y - d.span.y) / d.span.h.max(1.0),
            };
            if let Some(tab) = state.tabs.get_mut(state.active) {
                tab.tree.set_ratio(&d.path, ratio);
            }
            self.relayout();
            return;
        }
        Self::update_link(state, self.config.links.file_paths);
        let resize = if state.selecting { None } else { resize_direction(&state.window, x, y, layout.scale) };
        let divider = if state.selecting { None } else { Self::divider_at(state, x, y).map(|d| d.dir) };
        let icon = match resize {
            Some(dir) => CursorIcon::from(dir),
            None if divider == Some(Dir::Right) => CursorIcon::ColResize,
            None if divider == Some(Dir::Down) => CursorIcon::RowResize,
            None if state.link.is_some() && state.modifiers.control_key() => CursorIcon::Pointer,
            None if matches!(layout.hit(x, y, state.tabs.len()), Hit::Grid) => CursorIcon::Text,
            None => CursorIcon::Default,
        };
        if icon != state.cursor_icon {
            state.cursor_icon = icon;
            state.window.set_cursor(icon);
        }

        if state.selecting {
            let (point, side, _, _) = Self::grid_point(state);
            let grid = Self::focused_geom(state).map_or(layout.grid, |g| g.grid);
            if let Some(tab) = state.tabs.get(state.active) {
                let mut term = tab.pane().term.lock();
                if let Some(sel) = term.selection.as_mut() {
                    sel.update(point, side);
                }
                // Dragging past the edges scrolls.
                if y < grid.y {
                    term.scroll_display(Scroll::Delta(1));
                } else if y > grid.y + grid.h {
                    term.scroll_display(Scroll::Delta(-1));
                }
            }
            state.window.request_redraw();
        }
    }

    /// Scroll a pane so the scrollbar's thumb is centered at `y`.
    fn scroll_to(state: &mut WindowState, slot: usize, y: f32) {
        let layout = state.renderer.layout();
        let Some(tab) = state.tabs.get(state.active) else { return };
        let Some(g) = tab_geometry(&layout, tab).0.into_iter().find(|g| g.slot == slot) else { return };
        let Some(s) = tab.slots.get(slot) else { return };
        let track = scrollbar_track(&layout, &g);
        let mut term = s.pane.term.lock();
        let grid = term.grid();
        let (history, screen, offset) = (grid.history_size() as f32, grid.screen_lines() as f32, grid.display_offset() as i32);
        let at = ((y - track.y) / track.h.max(1.0)).clamp(0.0, 1.0);
        let top = at * (history + screen) - screen / 2.0;
        let target = (history - top).round().clamp(0.0, history) as i32;
        term.scroll_display(Scroll::Delta(target - offset));
        drop(term);
        state.scrolled_at = Some(Instant::now());
        state.window.request_redraw();
    }

    /// Find the link under the mouse while Ctrl is held.
    /// What's under the mouse: a URL, an OSC 8 link, or a file path that exists.
    fn update_link(state: &mut WindowState, file_paths: bool) {
        let (x, y) = (state.mouse.x as f32, state.mouse.y as f32);
        let over_grid = Self::focused_geom(state).is_some_and(|g| g.grid.contains(x, y));
        let busy = state.selecting || state.context.is_some() || state.commands.is_some() || state.menu.is_some() || state.agents.is_some();
        let link = if over_grid && !busy { Self::link_under_mouse(state, file_paths) } else { None };
        let ctrl = state.modifiers.control_key();
        if link != state.link {
            state.link = link;
            state.link_since = Instant::now();
            state.window.request_redraw();
        }
        let icon = if state.link.is_some() && ctrl { CursorIcon::Pointer } else if over_grid { CursorIcon::Text } else { state.cursor_icon };
        if icon != state.cursor_icon && (over_grid || state.cursor_icon == CursorIcon::Pointer) {
            state.cursor_icon = icon;
            state.window.set_cursor(icon);
            state.window.request_redraw();
        }
    }

    fn link_under_mouse(state: &mut WindowState, file_paths: bool) -> Option<Link> {
        let (point, ..) = Self::grid_point(state);
        let tab = state.tabs.get(state.active)?;
        let pane = tab.pane();
        let (url, candidate) = {
            let term = pane.term.lock();
            match crate::links::link_at(&term, point).filter(|l| !l.url.starts_with("nterm:")) {
                Some(l) => (Some(l), None),
                None => (None, if file_paths { crate::links::path_at(&term, point) } else { None }),
            }
        };
        let cwd = pane.signals.lock().cwd.clone();
        // file:// hyperlinks open like paths printed in the output.
        let candidate = match url {
            Some(l) => match crate::links::file_uri_path(&l.url) {
                Some(path) => Some((l.start, l.end, crate::links::FileRef { path, line: None, col: None })),
                None => return Some(l),
            },
            None => candidate,
        };
        let (start, end, file) = candidate?;
        let posix = posix_paths(&pane.profile);
        let distro = wsl_distro(&pane.profile);
        let key = (file.path.clone(), cwd.clone());
        let found = match &state.file_cache {
            Some((k, found)) if *k == key => found.clone(),
            _ => {
                let found = crate::links::resolve_file(&file, cwd.as_deref(), posix, distro.as_deref());
                state.file_cache = Some((key, found.clone()));
                found
            }
        }?;
        let target = FileTarget { line: file.line, col: file.col, ..found };
        Some(Link { start, end, url: target.with_position(&target.shell_path), file: Some(target) })
    }

    /// Right-click: copy, paste, the link under the mouse, and pane actions.
    fn open_context_menu(&mut self, x: f32, y: f32) {
        let Some(state) = self.state.as_mut() else { return };
        let has_selection = state.tabs.get(state.active).is_some_and(|t| t.pane().term.lock().selection.as_ref().is_some_and(|s| !s.is_empty()));
        let has_text = state.clipboard.as_mut().is_some_and(|cb| cb.get_text().is_ok_and(|t| !t.is_empty()) || cb.get_image().is_ok());
        let file_paths = self.config.links.file_paths;
        let link = Self::link_under_mouse(state, file_paths);
        let mut items: Vec<(String, String, Option<Action>)> = Vec::new();
        if let Some(link) = link {
            match link.file {
                Some(t) => {
                    let open = if t.dir { "Open folder".to_string() } else { format!("Open in {}", editor_name(&self.config.links.editor)) };
                    items.push((open, "Ctrl+click".into(), Some(Action::OpenFile(t.clone()))));
                    items.push(("Copy path".into(), String::new(), Some(Action::CopyText(t.with_position(&t.shell_path)))));
                }
                None => {
                    items.push(("Open link".into(), "Ctrl+click".into(), Some(Action::OpenUrl(link.url.clone()))));
                    items.push(("Copy link address".into(), String::new(), Some(Action::CopyText(link.url.clone()))));
                }
            }
        }
        let split = state.tabs.get(state.active).is_some_and(|t| t.slots.len() > 1);
        let marked = state.tabs.get(state.active).is_some_and(|t| t.pane().signals.lock().prompts > 0);
        // The command under the mouse, with what it printed (shell integration).
        if marked {
            let (point, ..) = Self::grid_point(state);
            let tab = &state.tabs[state.active];
            let (block, idle) = {
                let term = tab.pane().term.lock();
                let signals = tab.pane().signals.lock();
                (crate::marks::block_at(&term, point.line), signals.at_prompt() && signals.command_started.is_none() && !term.mode().contains(TermMode::ALT_SCREEN))
            };
            if let Some(cmd) = block.as_ref().and_then(|b| b.command.clone()) {
                items.push(("Copy command".into(), middle_truncate(&cmd, 28), Some(Action::CopyText(cmd.clone()))));
                let output = block.as_ref().and_then(|b| b.output.clone());
                let lines = output.as_ref().map_or(String::new(), |o| format!("{} lines", o.lines().count()));
                items.push(("Copy its output".into(), lines, output.map(Action::CopyText)));
                items.push(("Run it again".into(), String::new(), idle.then_some(Action::RunCommand(cmd))));
            }
        }
        items.extend([
            ("Copy".to_string(), "Ctrl+C".to_string(), has_selection.then_some(Action::Copy)),
            ("Paste".into(), "Ctrl+V".into(), has_text.then_some(Action::Paste)),
            ("Select all".into(), String::new(), Some(Action::SelectAll)),
            ("Quick select".into(), "Ctrl+Shift+Space".into(), Some(Action::QuickSelect)),
            ("Copy mode".into(), "Ctrl+Shift+M".into(), Some(Action::CopyMode)),
            ("Copy last command's output".into(), String::new(), marked.then_some(Action::CopyLastOutput)),
            ("Search…".into(), "Ctrl+Shift+F".into(), Some(Action::Search)),
            ("Split right".into(), "Ctrl+Shift+D".into(), Some(Action::SplitRight)),
            ("Split down".into(), "Ctrl+Shift+E".into(), Some(Action::SplitDown)),
        ]);
        if split {
            items.push(("Swap with the next pane".into(), "Ctrl+Shift+S".into(), Some(Action::SwapPanes)));
        }
        items.extend([
            (if state.tabs.get(state.active).is_some_and(|t| t.slot().read_only) { "Make pane writable" } else { "Make pane read-only" }.into(), String::new(), Some(Action::ToggleReadOnly)),
            (if split { "Close pane" } else { "Close tab" }.into(), "Ctrl+Shift+W".into(), Some(Action::ClosePane)),
            ("Save output to a file".into(), String::new(), Some(Action::SaveScrollback)),
            ("Clear scrollback".into(), String::new(), Some(Action::ClearScrollback)),
        ]);
        state.link = None;
        state.context = Some(ContextMenu { x, y, items, selected: None });
        state.window.request_redraw();
    }

    /// Right-click on a tab: what you can do with it.
    fn open_tab_menu(&mut self, x: f32, y: f32) {
        let Some(state) = self.state.as_mut() else { return };
        let Some(tab) = state.tabs.get(state.active) else { return };
        let split = tab.slots.len() > 1;
        let n = state.tabs.len();
        let items: Vec<(String, String, Option<Action>)> = vec![
            ("Rename tab".into(), "double-click".into(), Some(Action::RenameTab)),
            ("Color…".into(), String::new(), Some(Action::PickTabColor)),
            ("Duplicate tab".into(), String::new(), Some(Action::DuplicateTab)),
            ("Split right".into(), "Ctrl+Shift+D".into(), Some(Action::SplitRight)),
            ("Move pane to a new tab".into(), String::new(), split.then_some(Action::PaneToTab)),
            ("Broadcast to all panes".into(), "Ctrl+Shift+B".into(), split.then_some(Action::ToggleBroadcast)),
            ("Close tabs to the right".into(), String::new(), (state.active + 1 < n).then_some(Action::CloseTabsRight)),
            ("Close other tabs".into(), String::new(), (n > 1).then_some(Action::CloseOtherTabs)),
            ("Reopen closed tab".into(), String::new(), (!state.closed.is_empty()).then_some(Action::ReopenTab)),
            ("Close tab".into(), "middle-click".into(), Some(Action::CloseTab)),
        ];
        state.context = Some(ContextMenu { x, y, items, selected: None });
        state.window.request_redraw();
    }

    /// Mouse and keys while the right-click menu is open; returns true if handled.
    fn context_menu_click(&mut self, event_loop: &ActiveEventLoop, pressed: bool) -> bool {
        let Some(state) = self.state.as_mut() else { return false };
        let Some(menu) = state.context.as_ref() else { return false };
        if !pressed {
            return true;
        }
        let (x, y) = (state.mouse.x as f32, state.mouse.y as f32);
        let (_, rows) = state.renderer.layout().context_menu_rects(menu.x, menu.y, menu.items.len());
        let action = rows.iter().position(|r| r.contains(x, y)).and_then(|i| menu.items[i].2.clone());
        state.context = None;
        state.window.request_redraw();
        if let Some(action) = action {
            self.run_action(event_loop, action);
        }
        true
    }

    /// Open a file from the output in the editor (or a folder in the file manager).
    fn open_file(&mut self, target: &FileTarget) {
        if let Err(e) = open_file_with(target, &self.config.links.editor) {
            log::warn!("could not open {}: {e}", target.host.display());
            self.toast(format!("Couldn't open it: {e}"));
        }
    }

    fn handle_wheel(&mut self, delta: MouseScrollDelta) {
        let Some(state) = self.state.as_mut() else { return };
        let cell_h = state.renderer.layout().cell_h as f64;
        let lines = match delta {
            MouseScrollDelta::LineDelta(_, y) => (y * 3.0) as i32,
            MouseScrollDelta::PixelDelta(p) => (p.y / cell_h) as i32,
        };
        if lines == 0 {
            return;
        }
        if state.modifiers.control_key() {
            state.renderer.zoom(lines.signum() as f32, self.config.font.size);
            self.relayout();
            return;
        }
        let (x, y) = (state.mouse.x as f32, state.mouse.y as f32);
        // Over the theme builder, the wheel scrolls its theme list.
        let layout = state.renderer.layout();
        if layout.side.contains(x, y) && state.side.is_some() {
            let max = self.side_content().map_or(0, |c| c.items.len().saturating_sub(1));
            let Some(state) = self.state.as_mut() else { return };
            if let Some(side) = state.side.as_mut() {
                side.scroll = (side.scroll as i32 - lines.signum() * 3).clamp(0, max as i32) as usize;
                state.window.request_redraw();
            }
            return;
        }
        if let Some(tb) = state.theme_builder.as_mut() {
            let r = layout.theme_builder_rects(tb.names.len());
            if r.panel.contains(x, y) {
                let max = tb.names.len().saturating_sub(r.theme_rows.len());
                tb.scroll = (tb.scroll as i32 - lines.signum()).clamp(0, max as i32) as usize;
                state.window.request_redraw();
                return;
            }
        }
        // Scroll the pane under the mouse, focused or not.
        let Some(g) = Self::geom_at(state, x, y).or_else(|| Self::focused_geom(state)) else { return };
        let (col, line, _) = Self::cell_in(state, &g);
        let Some(tab) = state.tabs.get(state.active) else { return };
        let Some(pane) = tab.slots.get(g.slot).map(|s| &s.pane) else { return };
        let mode = *pane.term.lock().mode();
        let mouse_mode = (mode.intersects(TermMode::MOUSE_MODE) && !state.modifiers.shift_key()).then_some(mode);
        if let Some(mode) = mouse_mode {
            let b = if lines > 0 { TermButton::WheelUp } else { TermButton::WheelDown };
            for _ in 0..lines.unsigned_abs() {
                if let Some(bytes) = input::mouse_report(b, true, false, col, line, state.modifiers, mode) {
                    pane.write(bytes);
                }
            }
        } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            // Full-screen apps without mouse support get arrow keys.
            let seq: &[u8] = if lines > 0 { b"\x1bOA" } else { b"\x1bOB" };
            pane.write(seq.repeat(lines.unsigned_abs() as usize));
        } else {
            pane.scroll(Scroll::Delta(lines));
            state.scrolled_at = Some(Instant::now());
            state.window.request_redraw();
        }
    }

    // --- Drawing ---

    fn status_view(&self, state: &WindowState) -> StatusView {
        let mut status = StatusView::default();
        let snap = self.monitor.snapshot();
        let Some(tab) = state.tabs.get(state.active) else { return status };
        let slot = tab.slot();
        let pane = &slot.pane;

        status.dot = Some(profile_color(&pane.profile));
        // Claude's state: the focused pane's session, else one running in another pane
        // of this tab (so splitting off a shell doesn't hide it), labelled with its pane.
        fn live(sl: &Slot) -> Option<&nterm_claude::ClaudeSession> {
            sl.claude.as_ref().filter(|s| crate::claude::mark(s).is_some())
        }
        let claude = live(slot).map(|s| (s, None)).or_else(|| {
            tab.slots.iter().enumerate().filter(|(i, _)| *i != tab.focus).find_map(|(i, sl)| live(sl).map(|s| (s, Some(i))))
        });
        if let Some(hint) = slot.closing_hint() {
            status.badge = Some((hint.into(), state.renderer.palette().colors[3]));
        } else if let Some(note) = tab.resume_note() {
            let palette = state.renderer.palette();
            status.badge = Some((format!("✳ {note}"), nterm_render::palette::mix(palette.chrome, palette.foreground, 0.5)));
        } else if let Some((session, other)) = claude {
            let color = if session.status == nterm_claude::Status::WaitingForInput {
                state.renderer.palette().colors[3]
            } else {
                let muted = nterm_render::palette::mix(state.renderer.palette().chrome, state.renderer.palette().foreground, 0.5);
                match crate::claude::mark(session) {
                    Some(ClaudeMark::Background) => nterm_render::palette::mix(state.renderer.palette().chrome, CLAUDE_COLOR, 0.75),
                    _ if session.no_news.is_some() => muted,
                    _ => CLAUDE_COLOR,
                }
            };
            let mut text = crate::claude::status_badge(session);
            if let Some(i) = other {
                text.push_str(&format!(" · pane {}", i + 1));
            }
            status.badge = Some((text, color));
        }
        // Modes you're in say so, and how to get out.
        let palette = state.renderer.palette();
        if state.copy_mode.is_some() {
            status.badge = Some(("COPY MODE  arrows/hjkl w b e · v select · V lines · y copy · Esc".into(), palette.colors[3]));
        } else if let Some(q) = &state.quick {
            let text = match q.mode {
                QuickMode::Copy => "QUICK SELECT  type a label to copy it · Shift+label types it · Esc",
                QuickMode::Open => "OPEN  type a label to open it · Esc",
            };
            status.badge = Some((text.into(), palette.colors[3]));
        } else if let Some(tb) = &state.theme_builder {
            let keys = match (&tb.input, tb.focus) {
                (Some(_), _) => "Enter to confirm · Esc cancels",
                (None, TbFocus::Themes) => "↑↓ preview themes · Enter use · Tab edit colors · Ctrl+S save · Esc",
                (None, TbFocus::Colors) => "arrows pick a color · # hex · Tab sliders · Ctrl+S save · Esc",
                (None, TbFocus::Sliders) => "↑↓ channel · ←→ adjust · Tab themes · Ctrl+S save · Esc",
            };
            let edited = if tb.dirty() { " (edited)" } else { "" };
            status.badge = Some((format!("THEME {}{edited}  {keys}", tb.base), palette.colors[3]));
        } else if tab.broadcast {
            status.badge = Some((format!("BROADCAST  typing goes to all {} panes · Ctrl+Shift+B stops", tab.slots.len()), palette.colors[3]));
        }
        // With Claude's badge showing, the profile name and foreground process are noise.
        let mut left = if status.badge.is_some() { Vec::new() } else { vec![pane.profile.name.clone()] };
        let signals = pane.signals.lock().clone();
        if let Some(cwd) = signals.cwd {
            left.push(shorten_path(&cwd));
        } else if pane.display_title() != pane.profile.name {
            left.push(pane.display_title().to_string());
        }
        let tree = pane.pid.and_then(|pid| snap.trees.get(&pid));
        if let Some(fg) = tree.and_then(|t| t.foreground.clone()).filter(|_| status.badge.is_none()) {
            left.push(format!("▶ {fg}"));
        }
        if slot.read_only {
            left.push("read-only".into());
        }
        if let Some(code) = slot.exit_code.filter(|_| pane.exited && !slot.viewer) {
            left.push(format!("exited with code {code}, press any key to close"));
        }
        status.left = left.join("   ");
        status.progress = signals.progress;

        if let Some(repo) = self.git.get(pane.id) {
            let palette = state.renderer.palette();
            for (text, color) in git_badges(&repo, palette) {
                status.right.push(Segment::Badge { text, color });
            }
        }
        // What may go when the bar is short of room (`spare`, below).
        let branch = (!status.right.is_empty()).then_some(0);
        let (mut wsl_vm, mut processes, mut meters, mut week_at) = (None, None, None, None);
        if let Some(t) = tree {
            processes = Some(status.right.len());
            status.right.push(Segment::Text { text: format!("{} {} · {}", t.processes, if t.processes == 1 { "proc" } else { "procs" }, human_bytes(t.mem)), warn: false });
        }
        if snap.mem_total > 0 {
            meters = Some(status.right.len());
            status.right.push(Segment::Meter {
                label: "CPU".into(),
                value: snap.cpu / 100.0,
                text: format!("{:>3.0}%", snap.cpu),
            });
            status.right.push(Segment::Meter {
                label: "RAM".into(),
                value: (snap.mem_used as f64 / snap.mem_total as f64) as f32,
                text: format!("{}/{}", human_bytes(snap.mem_used), human_bytes(snap.mem_total)),
            });
        }
        if let Some(wsl) = snap.wsl_vm_mem {
            wsl_vm = Some(status.right.len());
            status.right.push(Segment::Text { text: format!("WSL {}", human_bytes(wsl)), warn: false });
        }
        let size = pane.size();
        let panes = if tab.slots.len() > 1 { format!("pane {}/{} · ", tab.focus + 1, tab.slots.len()) } else { String::new() };
        let size_at = Some(status.right.len());
        status.right.push(Segment::Text { text: format!("{panes}{}×{}", size.cols, size.lines), warn: false });
        if self.config.status_bar.claude_usage
            && let Some(week) = self.plan_usage(state).week().cloned() {
                let color = if week.percent >= 90.0 { palette.colors[1] } else if week.percent >= 70.0 { palette.colors[3] } else { nterm_render::palette::mix(palette.chrome, palette.foreground, 0.5) };
                week_at = Some(status.right.len());
                status.right.push(Segment::Badge { text: format!("week {:.0}%", week.percent), color });
            }
        status.keys = state.pressed.as_ref().filter(|_| self.config.status_bar.keys).and_then(|p| p.label(Instant::now()));
        // The least useful first. The pull request and what wants you stay.
        status.spare = [wsl_vm, processes, size_at, meters.map(|cpu| cpu + 1), meters, week_at, branch].into_iter().flatten().collect();
        // Rightmost, so clicks there are easy to find (see `right_badge_at`).
        let (all, here) = Self::attention(state);
        if let Some((text, needs_you)) = crate::claude::attention_badge(&all, here) {
            status.right.push(Segment::Badge { text, color: palette.colors[if needs_you { 3 } else { 2 }] });
        }
        status.right.push(Segment::Badge { text: theme_segment(&self.config.theme.name), color: palette.accent });
        status
    }

    /// Apply Claude Code hook events from every pane; flash the taskbar when a background
    /// session finishes or needs input.
    fn sync_claude(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let now = SystemTime::now();
        let mut attention = false;
        let mut notes = Vec::new();
        for (i, tab) in state.tabs.iter_mut().enumerate() {
            let focus = tab.focus;
            let title = tab.title().to_string();
            for (si, slot) in tab.slots.iter_mut().enumerate() {
                let t = slot.sync_claude(now);
                let watching = state.focused && i == state.active && si == focus;
                slot.unread = crate::claude::unread_after(slot.unread, t, slot.claude.as_ref(), watching, now);
                if (t.finished || t.needs_input) && !watching {
                    if i != state.active {
                        tab.activity = true;
                    }
                    attention = true;
                    if !state.focused && let Some(c) = slot.claude.as_ref() {
                        let (head, body) = if t.needs_input {
                            ("Claude Code needs you", c.attention.clone().unwrap_or_else(|| "Waiting for your input".into()))
                        } else {
                            ("Claude Code finished", c.last_prompt.as_ref().map(|p| format!("\u{201c}{p}\u{201d}")).unwrap_or_default())
                        };
                        let body = if body.is_empty() { title.clone() } else { format!("{body} · {title}") };
                        notes.push((slot.pane.id, head, body));
                    }
                }
            }
        }
        if attention {
            flash(state, &self.config);
        }
        if self.config.notifications.claude {
            for (id, head, body) in notes {
                self.notify(id, head, &body);
            }
        }
    }

    /// Keep up with the questions that sessions have open, and look for those that the
    /// Agents tab could answer.
    fn sync_answers(&mut self) {
        let on = self.config.claude.answer_questions;
        let now = SystemTime::now();
        let Some(state) = self.state.as_mut() else { return };
        let shows = state.side.as_ref().is_some_and(|s| s.tab == SideTab::Agents);
        for slot in state.tabs.iter_mut().flat_map(|t| t.slots.iter_mut()) {
            crate::answering::follow(&mut slot.answering, slot.claude.as_ref(), on, now);
            let (Some(session), Some(answering)) = (&slot.claude, slot.answering.as_mut().filter(|_| shows)) else { continue };
            if let Some(open) = answering.look() {
                let (proxy, pane) = (self.proxy.clone(), slot.pane.id);
                crate::answering::look(session, move |ask| {
                    let _ = proxy.send_event(UserEvent::Asked(pane, open, ask));
                });
            }
        }
    }

    /// Change what the side panel knows about a pane's open question.
    fn with_answering(&mut self, pane: PaneId, change: impl FnOnce(&mut crate::answering::Answering)) {
        let Some(state) = self.state.as_mut() else { return };
        if let Some(a) = state.tabs.iter_mut().flat_map(|t| t.slots.iter_mut()).find(|s| s.pane.id == pane).and_then(|s| s.answering.as_mut()) {
            change(a);
            state.pace.ask(Cause::Panels);
            state.window.request_redraw();
        }
    }

    /// Point the git watcher at each pane's current directory.
    fn sync_git(&mut self) {
        let default = self.default_distro();
        let Some(state) = self.state.as_mut() else { return };
        for slot in state.tabs.iter_mut().flat_map(|t| t.slots.iter_mut()) {
            let Some((cwd, distro)) = pane_dir(slot, default.as_deref()) else { continue };
            if Some(&cwd) != slot.git_cwd.as_ref() {
                slot.git_cwd = Some(cwd.clone());
                self.git.set_target(slot.pane.id, cwd, distro);
            }
        }
    }

    fn render(&mut self) {
        self.sync_git();
        self.sync_claude();
        self.sync_answers();
        // Nothing to draw while minimized: building a frame Windows won't show
        // cost as much as showing it. Restoring the window resizes and redraws it.
        let minimized = self.state.as_ref().is_some_and(|s| s.window.is_minimized() == Some(true));
        self.monitor.set_paused(minimized || !self.config.status_bar.enabled);
        if minimized {
            if let Some(state) = self.state.as_mut() {
                state.pace.rest();
            }
            return;
        }
        let started = Instant::now();
        let status = match self.state.as_ref() {
            Some(state) => self.status_view(state),
            None => return,
        };
        // The side panel: keep the git data current while it shows, and build its rows.
        let side_tab = self.state.as_ref().and_then(|s| s.side.as_ref()).map(|s| s.tab);
        if side_tab == Some(SideTab::Git) {
            self.refresh_git_panel(false);
        }
        if side_tab == Some(SideTab::Ci) {
            self.actions.set_repos(self.ci_repos());
            self.actions.set_discover(self.config.panels.ci_all_repos);
        }
        self.actions.set_active(side_tab == Some(SideTab::Ci));
        self.runners.set_active(side_tab == Some(SideTab::Runners));
        self.runners.set_background(self.config.panels.runner_minutes);
        self.a32.set_active(side_tab == Some(SideTab::A32));
        self.secrets.set_active(side_tab == Some(SideTab::Vault));
        self.take_secrets();
        let (side_content, side_view) = self.side_view().unzip();
        let time = self.start.elapsed().as_secs_f32();
        let commands_list = if self.state.as_ref().is_some_and(|s| s.commands.is_some()) { self.command_list() } else { Vec::new() };
        let Some(state) = self.state.as_mut() else { return };
        // Preview the theme the palette's selection is on; go back when it moves off.
        let preview = state.commands.as_ref().and_then(|p| {
            let hits = crate::commands::filter(&commands_list, p.filter());
            let (i, _) = hits.get(p.selected.min(hits.len().saturating_sub(1)))?;
            match &commands_list[*i].action {
                Action::SetTheme(name) => Some(name.clone()),
                _ => None,
            }
        });
        if let Some(tb) = state.theme_builder.as_ref() {
            // The builder's theme draws everything while it's open.
            state.renderer.set_theme(&tb.theme);
            state.theme_preview = Some(String::new());
        } else if preview != state.theme_preview {
            let theme = preview.as_deref().map_or_else(|| self.config.theme.resolve(), |n| self.config.theme.resolve_as(n));
            state.renderer.set_theme(&theme);
            state.theme_preview = preview;
        }

        // Scrollbars first: they update each pane's cached prompt positions.
        let searching = state.search.is_some();
        let scrolled = state.scrolled_at.map(|t| t.elapsed().as_secs_f32());
        let sb_layout = state.renderer.layout();
        let sb_geoms = state.tabs.get(state.active).map(|t| tab_geometry(&sb_layout, t).0).unwrap_or_default();
        let scrollbars: Vec<Option<ScrollbarView>> = sb_geoms
            .iter()
            .map(|g| {
                let slot = state.tabs.get_mut(state.active)?.slots.get_mut(g.slot)?;
                scrollbar_view(slot, &sb_layout, g, searching, scrolled, state.renderer.palette())
            })
            .collect();
        let scrollbar_fading = scrollbars.iter().flatten().any(|b| b.alpha > 0.0 && b.alpha < 1.0) || scrolled.is_some_and(|t| t < 1.5);
        let signals: Vec<_> = state.tabs.iter().map(|t| t.pane().signals.lock().progress).collect();
        for (t, p) in state.tabs.iter_mut().zip(&signals) {
            t.drawn_progress = *p;
        }
        let tabs: Vec<TabView> = state
            .tabs
            .iter()
            .zip(&signals)
            .map(|(t, p)| TabView {
                title: t.label(),
                dot: profile_color(&t.pane().profile),
                claude: t.claude_mark(),
                progress: *p,
                exited: t.pane().exited,
                activity: t.activity,
                color: t.color.map(|i| hex_color(TAB_COLORS[i].1)),
            })
            .collect();
        let menu = state.menu.as_ref().map(|m| MenuView {
            title: "New tab",
            items: self.profiles.iter().map(|p| (p.name.clone(), profile_color(p))).collect(),
            selected: m.selected,
        });

        let now = SystemTime::now();
        let agents = state.agents.map(|selected| AgentsView {
            sessions: agent_slots(&state.tabs)
                .into_iter()
                .filter_map(|(i, si)| {
                    let slot = &state.tabs[i].slots[si];
                    crate::claude::agent_view(slot.pane.display_title(), slot.claude.as_ref()?, now)
                })
                .collect(),
            selected,
        });
        let claude_working = state.tabs.iter().flat_map(|t| &t.slots).any(|s| s.claude.as_ref().and_then(crate::claude::mark) == Some(ClaudeMark::Working));

        let (cause, since_frame) = state.pace.begin(started);
        let dt = since_frame.as_secs_f32().min(0.1);
        let intro = state.intro.map(|t| t.elapsed().as_secs_f32()).filter(|&t| t < INTRO_SECONDS);
        if intro.is_none() {
            state.intro = None;
        }
        let toast = state.toast.as_ref().map(|(m, t)| (m.clone(), t.elapsed().as_secs_f32())).filter(|(_, t)| *t < 2.2);
        let toast_view = toast.as_ref().map(|(m, t)| (m.as_str(), (t / 0.15).min(1.0).min((2.2 - t) / 0.4)));

        // A token being typed shows as dots.
        let palette_items = state.commands.as_ref().map(|p| (if p.prompt == Some(Prompt::VaultToken) { "•".repeat(p.query.chars().count()) } else { p.query.clone() }, p.selected, p.prompt));
        // Wait for the display before locking the terminals, not after.
        let frame = match state.renderer.next_frame() {
            Ok(Some(frame)) => {
                state.skipped_frames = 0;
                frame
            }
            skipped => {
                if let Err(e) = skipped {
                    log::error!("render: {e:#}");
                }
                // This would leave stale (or black) pixels: try again soon, backing off to
                // once a second while Windows keeps refusing (e.g. a locked screen).
                let retry = Duration::from_millis(100 << state.skipped_frames.min(3)).min(Duration::from_secs(1));
                state.skipped_frames = state.skipped_frames.saturating_add(1);
                let now = Instant::now();
                state.pace.schedule(now + retry, Cause::Other);
                state.frames.add(cause, now - started);
                return;
            }
        };
        // Lock every visible pane once; the focused one also drives the cursor and search.
        let layout = state.renderer.layout();
        let (geoms, dividers) = state.tabs.get(state.active).map(|t| tab_geometry(&layout, t)).unwrap_or_default();
        let focus = state.tabs.get(state.active).map_or(0, |t| t.focus);
        let guards: Vec<_> = geoms.iter().map(|g| state.tabs[state.active].slots[g.slot].pane.term.lock()).collect();
        let focused_term = geoms.iter().position(|g| g.slot == focus).map(|i| &*guards[i]);

        // Cursor: glide toward the real position, blink while typing.
        let mut gliding = false;
        let cursor_target = focused_term.map(|t| {
            let c = t.grid().cursor.point;
            (c.column.0 as f32, (c.line.0 + t.grid().display_offset() as i32) as f32)
        });
        let glide = match (cursor_target, self.config.cursor.smooth) {
            (Some(target), true) => {
                let pos = match state.cursor_anim {
                    Some(a) if (a.1 - target.1).abs() <= 6.0 => {
                        let k = 1.0 - (-dt * 30.0).exp();
                        let p = (a.0 + (target.0 - a.0) * k, a.1 + (target.1 - a.1) * k);
                        if (p.0 - target.0).abs() + (p.1 - target.1).abs() < 0.02 { target } else { p }
                    }
                    _ => target,
                };
                gliding = pos != target;
                state.cursor_anim = Some(pos);
                Some(pos)
            }
            _ => None,
        };
        let since_key = state.blink_epoch.elapsed().as_secs_f32();
        let blinking = self.config.cursor.blink && state.focused && since_key < 12.0;
        let cursor_alpha = if blinking {
            (1.5 * (since_key * std::f32::consts::TAU).cos() + 0.5).clamp(0.0, 1.0)
        } else {
            1.0
        };

        let commands = palette_items.as_ref().map(|(query, selected, prompt)| {
            // A prompt's entries are built from the typed text; don't match it against them.
            let items: Vec<_> = crate::commands::filter(&commands_list, if prompt.is_some() { "" } else { query }).into_iter().map(|(_, item)| item).collect();
            let selected = (*selected).min(items.len().saturating_sub(1));
            let placeholder = match prompt {
                Some(Prompt::Rename) => "New name for this tab…",
                Some(Prompt::Agent) => "What should Claude work on? It gets its own git worktree and tab…",
                Some(Prompt::Paste) => "This shell runs each pasted line as it arrives. Paste anyway?",
                Some(Prompt::Recent) => "Recent commands: Enter types it at the prompt (without running it)…",
                Some(Prompt::TabColor) => "A color for this tab…",
                Some(Prompt::Commit) => "Commit message…",
                Some(Prompt::VaultToken) => "Paste a Vault token…",
                Some(Prompt::EnvName) => "Environment variable name…",
                None => PALETTE_PLACEHOLDER,
            };
            CommandsView { query, placeholder, items, selected }
        });
        let popup = Self::popup(state);
        let search = state.search.as_mut().map(|s| s.view(focused_term));
        // Where the hovered link goes, once the mouse has rested on it a moment.
        const TIP_DELAY: Duration = Duration::from_millis(450);
        let overlay = popup || search.is_some();
        let tip_wait = state.link.as_ref().filter(|_| self.config.links.preview && !overlay && !state.selecting).map(|_| TIP_DELAY.saturating_sub(state.link_since.elapsed()));
        // Start fetching a GitHub link's preview as soon as it's hovered.
        let preview = state.link.as_ref().filter(|l| l.file.is_none() && tip_wait.is_some()).and_then(|l| self.unfurl.get(&l.url));
        let tooltip = state.link.as_ref().filter(|_| tip_wait == Some(Duration::ZERO)).and_then(|l| {
            let g = geoms.iter().find(|g| g.slot == focus)?;
            let offset = focused_term?.grid().display_offset() as i32;
            let line = (l.start.line.0 + offset) as f32;
            let anchor = Rect { x: g.grid.x + l.start.column.0 as f32 * layout.cell_w, y: g.grid.y + line * layout.cell_h, w: layout.cell_w, h: layout.cell_h };
            let menu = if self.config.clipboard.right_click == "menu" { " · right-click for more" } else { "" };
            let (text, hint) = match &l.file {
                Some(t) if t.dir => (t.shell_path.clone(), format!("Ctrl+click to open the folder{menu}")),
                Some(_) => (l.url.clone(), format!("Ctrl+click to open in {}{menu}", editor_name(&self.config.links.editor))),
                None => match &preview {
                    Some(info) => (middle_truncate(&l.url, 100), format!("{} · Ctrl+click to open", info.detail)),
                    None => (middle_truncate(&l.url, 100), format!("Ctrl+click to open{menu}")),
                },
            };
            Some(TooltipView { anchor, title: preview.as_ref().map(|i| i.title.clone()), text, hint })
        });
        // What answers a question, unless something hides it.
        let hidden = popup || search.as_ref().is_some_and(|s| s.history_mode);
        let controls = match (&side_content, &side_view) {
            (Some(content), Some(view)) if !hidden => content.controls(layout.side_panel_items(view)),
            _ => Vec::new(),
        };
        let ui = Ui {
            tabs,
            active: state.active,
            hover: state.hover,
            maximized: state.window.is_maximized(),
            focused: state.focused,
            panes: geoms
                .iter()
                .zip(&guards)
                .zip(scrollbars)
                .map(|((g, t), scrollbar)| {
                    let tab = &state.tabs[state.active];
                    let signals = tab.slots[g.slot].pane.signals.lock();
                    let marks = crate::marks::visible(t, &signals, g.lines);
                    let focused = g.slot == focus;
                    let hints = state.quick.as_ref().filter(|_| focused).map(|q| hint_views(q, t, g.lines)).unwrap_or_default();
                    let copy_cursor = state.copy_mode.as_ref().filter(|_| focused).and_then(|c| c.screen_cursor(t, g.lines));
                    let header = if hints.is_empty() { crate::marks::header(t, &signals).map(|h| header_view(&h, &signals)) } else { None };
                    let flash = state.bell.filter(|(id, _)| *id == tab.slots[g.slot].pane.id).map_or(0.0, |(_, at)| (1.0 - at.elapsed().as_secs_f32() / 0.2).max(0.0));
                    let masked = if self.masked.is_empty() { Vec::new() } else { mask_view(t, g.lines, &self.masked) };
                    PaneView { term: t, grid: g.grid, lines: g.lines, focused, marks, hints, copy_cursor, header, scrollbar, broadcast: tab.broadcast, flash, masked }
                })
                .collect(),
            dividers: dividers.iter().map(|d| d.rect).collect(),
            cursor: CursorView { visible: true, alpha: cursor_alpha, glide },
            link: state.link.as_ref().filter(|_| state.modifiers.control_key()).map(|l| (l.start, l.end)),
            tooltip,
            context_menu: state.context.as_ref().map(|m| ContextMenuView {
                x: m.x,
                y: m.y,
                items: m.items.iter().map(|(l, h, a)| (l.clone(), h.clone(), a.is_some())).collect(),
                selected: m.selected,
            }),
            commands,
            intro,
            toast: toast_view,
            status,
            menu,
            search,
            agents,
            side_panel: side_view,
            theme_builder: state.theme_builder.as_ref().map(|tb| {
                let visible = layout.theme_builder_rects(tb.names.len()).theme_rows.len();
                tb.view(visible, &self.config.theme.name)
            }),
            time,
        };
        let drawn = state.renderer.draw_frame(&ui, &frame);
        drop(ui);
        drop(guards);
        state.renderer.present(frame, drawn);

        // Animations redraw on a timer rather than every vsync, each as often as it needs.
        let flashing = state.bell.is_some_and(|(_, at)| at.elapsed() < Duration::from_millis(220));
        if !flashing {
            state.bell = None;
        }
        let moving = Moving {
            smooth: intro.is_some() || gliding || toast.is_some() || scrollbar_fading || flashing,
            caret: blinking || state.search.is_some() || state.commands.is_some() || state.theme_builder.as_ref().is_some_and(|t| t.input.is_some()),
            sweeping: signals.iter().any(|p| matches!(p, Some(Progress::Indeterminate))),
            working: claude_working,
            ages: state.side.is_some() || state.agents.is_some(),
        };
        let now = Instant::now();
        state.pace.schedule(now + animation_interval(state.focused, moving), Cause::Animation);
        if let Some(side) = state.side.as_mut() {
            side.shown.note(controls, now);
        }
        // Take the key combination away again.
        if let Some(left) = state.pressed.as_ref().and_then(|p| p.left(now)) {
            state.pace.schedule(now + left, Cause::Input);
        } else {
            state.pressed = None;
        }
        // Come back when the link preview is due.
        if let Some(wait) = tip_wait.filter(|w| !w.is_zero()) {
            state.pace.schedule(now + wait + Duration::from_millis(5), Cause::Input);
        }
        state.frames.add(cause, now - started);
    }
}

/// What a click on the side panel would hit first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Over {
    Nothing,
    /// The search bar, or the history's results.
    Search,
    /// A palette, list or menu: any click is for that.
    Popup,
}

/// See [`App::over_side`]. `search`: whether the open search is in the history.
fn over_side(popup: bool, search: Option<bool>, layout: &Layout, x: f32, y: f32) -> Over {
    match search {
        _ if popup => Over::Popup,
        Some(history) if layout.search_covers(history, x, y) => Over::Search,
        _ => Over::Nothing,
    }
}

/// Where a pane's scrollbar goes: in the padding at its right edge.
fn scrollbar_track(layout: &Layout, g: &PaneGeom) -> Rect {
    let s = layout.scale;
    let w = (4.0 * s).round().max(3.0);
    let x = (g.area.x + g.area.w - w - (4.0 * s).round()).max(g.grid.x + g.grid.w + s);
    Rect { x, y: g.grid.y, w, h: g.grid.h }
}

/// The scrollbar, while scrolled back, searching, or just after scrolling; with
/// the scrollback's prompts marked green / red.
fn scrollbar_view(slot: &mut Slot, layout: &Layout, g: &PaneGeom, searching: bool, scrolled: Option<f32>, palette: &Palette) -> Option<ScrollbarView> {
    let term = slot.pane.term.lock();
    let grid = term.grid();
    let history = grid.history_size();
    if history == 0 || term.mode().contains(TermMode::ALT_SCREEN) {
        return None;
    }
    let offset = grid.display_offset();
    let alpha = if offset > 0 || searching {
        1.0
    } else {
        let t = scrolled?;
        (1.0 - (t - 1.0) / 0.4).clamp(0.0, 1.0)
    };
    if alpha <= 0.0 {
        return None;
    }
    let screen = grid.screen_lines();
    let total = (history + screen) as f32;
    let (prompts, exits) = {
        let signals = slot.pane.signals.lock();
        (signals.prompts, signals.exits.len())
    };
    let fresh = slot.prompt_marks.as_ref().is_some_and(|((p, e, h, at), _)| *p == prompts && *e == exits && *h == history && at.elapsed() < Duration::from_secs(1));
    if !fresh && prompts > 0 {
        let signals = slot.pane.signals.lock();
        let marks = crate::marks::prompts(&term).into_iter().map(|(line, n)| ((line.0 + history as i32) as f32 / total, signals.exit_code(n))).collect();
        slot.prompt_marks = Some(((prompts, exits, history, Instant::now()), marks));
    }
    let marks = slot
        .prompt_marks
        .as_ref()
        .filter(|_| prompts > 0)
        .map(|(_, m)| {
            m.iter()
                .map(|&(at, code)| {
                    let color = match code {
                        Some(0) => palette.colors[2],
                        Some(_) => palette.colors[1],
                        None => nterm_render::palette::mix(palette.background, palette.foreground, 0.5),
                    };
                    (at, color)
                })
                .collect()
        })
        .unwrap_or_default();
    Some(ScrollbarView {
        track: scrollbar_track(layout, g),
        thumb: ((history - offset) as f32 / total, screen as f32 / total),
        marks,
        alpha,
    })
}

fn hint_views<T: alacritty_terminal::event::EventListener>(q: &QuickSelect, term: &alacritty_terminal::Term<T>, lines: usize) -> Vec<HintView> {
    let offset = term.grid().display_offset() as i32;
    q.hints
        .iter()
        .filter(|h| h.label.starts_with(&q.typed))
        .filter_map(|h| {
            let (l0, l1) = (h.start.line.0 + offset, h.end.line.0 + offset);
            (l0 >= 0 && (l0 as usize) < lines).then(|| HintView {
                start: (l0 as usize, h.start.column.0),
                end: (l1.max(l0) as usize, h.end.column.0),
                label: h.label.clone(),
                typed: q.typed.len(),
            })
        })
        .collect()
}

fn header_view(h: &crate::marks::Header, signals: &nterm_term::Signals) -> HeaderView {
    let mut detail = match h.code {
        Some(0) => "✓".to_string(),
        Some(c) => format!("✗ {c}"),
        None if h.prompt == signals.prompts => "running".to_string(),
        None => String::new(),
    };
    if let Some(d) = h.duration {
        detail = if detail.is_empty() { crate::marks::human_duration(d) } else { format!("{detail} · {}", crate::marks::human_duration(d)) };
    }
    HeaderView { command: h.command.clone(), detail, failed: h.code.map(|c| c != 0) }
}

/// Every pane running Claude Code, as (tab, slot), in order.
fn agent_slots(tabs: &[Tab]) -> Vec<(usize, usize)> {
    tabs.iter()
        .enumerate()
        .flat_map(|(i, t)| t.slots.iter().enumerate().filter(|(_, s)| s.claude.is_some()).map(move |(si, _)| (i, si)))
        .collect()
}

/// Whether the profile's shell spells paths with / (WSL, Git Bash, Unix shells).
fn posix_paths(p: &Profile) -> bool {
    matches!(p.kind, ProfileKind::Wsl | ProfileKind::GitBash | ProfileKind::Unix) || (!cfg!(windows) && p.kind == ProfileKind::User)
}

/// The WSL distro a profile runs in (`wsl.exe -d <name>`).
/// Where a pane is working and in which WSL distro: Claude Code's directory while
/// it runs there (it knows its distro even inside a PowerShell tab), else the
/// shell's. A Linux path with no known distro belongs to the default one.
/// macOS: Cmd counts as Ctrl too, so Cmd+click opens links and Cmd+wheel zooms.
/// Elsewhere the modifiers are as they are.
fn cmd_as_ctrl(m: ModifiersState) -> ModifiersState {
    if cfg!(target_os = "macos") && m.super_key() { m | ModifiersState::CONTROL } else { m }
}

/// The modifiers a Cmd key is handled with: Ctrl+Shift, so Cmd+X and Cmd+Shift+X
/// both do what Ctrl+Shift+X does.
fn cmd_as_ctrl_shift(m: ModifiersState) -> ModifiersState {
    m | ModifiersState::CONTROL | ModifiersState::SHIFT
}

fn pane_dir(slot: &Slot, default_distro: Option<&str>) -> Option<(String, Option<String>)> {
    let claude = slot.claude.as_ref().filter(|c| c.status != nterm_claude::Status::Ended);
    let (cwd, distro) = match claude.and_then(|c| Some((c.cwd.clone()?, c.wsl_distro.clone()))) {
        Some(found) => found,
        None => {
            let cwd = slot.pane.signals.lock().cwd.clone().or_else(|| slot.pane.profile.cwd.as_ref().map(|p| p.to_string_lossy().into_owned()))?;
            (cwd, None)
        }
    };
    let distro = distro.or_else(|| wsl_distro(&slot.pane.profile));
    let distro = match distro {
        None if cfg!(windows) && cwd.starts_with('/') => default_distro.map(str::to_string),
        d => d,
    };
    Some((cwd, distro))
}

/// The cells of `term`'s visible lines that show one of `secrets`.
pub(crate) fn mask_view<T: alacritty_terminal::event::EventListener>(term: &alacritty_terminal::Term<T>, lines: usize, secrets: &[String]) -> Vec<(usize, usize)> {
    use alacritty_terminal::term::cell::Flags;
    let grid = term.grid();
    let offset = grid.display_offset() as i32;
    let cols = grid.columns();
    let mut text = Vec::with_capacity(lines);
    let mut wraps = Vec::with_capacity(lines);
    for line in 0..lines.min(grid.screen_lines()) {
        let row = &grid[Line(line as i32 - offset)];
        let cells: Vec<(char, usize)> = (0..cols).filter(|&c| !row[Column(c)].flags.contains(Flags::WIDE_CHAR_SPACER)).map(|c| (row[Column(c)].c, c)).collect();
        wraps.push(cols > 0 && row[Column(cols - 1)].flags.contains(Flags::WRAPLINE));
        text.push(cells);
    }
    crate::vault::mask_cells(&text, &wraps, secrets)
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

pub fn wsl_distro(p: &Profile) -> Option<String> {
    if p.kind != ProfileKind::Wsl {
        return None;
    }
    p.args.iter().position(|a| a == "-d" || a == "--distribution").and_then(|i| p.args.get(i + 1)).cloned()
}

/// Status bar pieces for a repo: branch, then PR and CI state in their colors.
pub fn git_badges(repo: &RepoStatus, palette: &nterm_render::Palette) -> Vec<(String, Rgba)> {
    let muted = nterm_render::palette::mix(palette.chrome, palette.foreground, 0.6);
    let mut out = vec![(format!("⎇ {} {}", repo.name, repo.head.label()), muted)];
    let checks = repo.checks.as_ref();
    let ci = checks.and_then(|c| match c.state {
        CheckState::Passing => Some(("✓".to_string(), palette.colors[2])),
        CheckState::Failing => Some((format!("✗ {} failing", c.failed), palette.colors[1])),
        CheckState::Pending => Some((format!("● {} running", c.pending), palette.colors[3])),
        CheckState::None => None,
    });
    match (&repo.pr, ci) {
        (Some(pr), ci) => {
            let draft = if pr.draft { " draft" } else { "" };
            let (mark, color) = ci.map(|(m, c)| (format!(" {m}"), c)).unwrap_or((String::new(), palette.accent));
            out.push((format!("#{}{draft}{mark}", pr.number), color));
        }
        (None, Some((mark, color))) => out.push((format!("CI {mark}"), color)),
        (None, None) => {}
    }
    out
}

fn repo_url(repo: &RepoStatus) -> Option<String> {
    repo.pr
        .as_ref()
        .map(|pr| pr.url.clone())
        .or_else(|| repo.remote.as_ref().map(|r| format!("https://github.com/{}/{}", r.owner, r.repo)))
}

/// Open an https URL in the default browser.
/// "https://example.com/very/long…/end": keeps both ends of a long URL.
fn middle_truncate(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s.to_string();
    }
    let head = max * 2 / 3;
    let tail = max - head - 1;
    format!("{}…{}", chars[..head].iter().collect::<String>(), chars[chars.len() - tail..].iter().collect::<String>())
}

/// VS Code's command-line launcher, if it's installed.
fn vscode() -> Option<std::path::PathBuf> {
    static FOUND: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    FOUND
        .get_or_init(|| {
            let names: &[&str] = if cfg!(windows) { &["code.cmd", "code.exe"] } else { &["code"] };
            let path = std::env::var_os("PATH")?;
            std::env::split_paths(&path).flat_map(|dir| names.iter().map(move |n| dir.join(n))).find(|p| p.is_file())
        })
        .clone()
}

/// What Ctrl+click opens files with, for hints.
fn editor_name(configured: &str) -> String {
    match configured.split_whitespace().next() {
        Some(cmd) => std::path::Path::new(cmd).file_stem().map_or(cmd.to_string(), |s| s.to_string_lossy().into_owned()),
        None if vscode().is_some() => "VS Code".into(),
        None => "the default app".into(),
    }
}

fn background(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console window flashing up for code.cmd and friends.
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

/// Open a file at its line in the configured editor, VS Code, or the default app.
fn open_file_with(t: &FileTarget, editor: &str) -> std::io::Result<()> {
    let host = t.host.to_string_lossy().into_owned();
    if t.dir {
        return open_path(&host);
    }
    if let Some(program) = editor.split_whitespace().next() {
        let args: Vec<String> = editor
            .split_whitespace()
            .skip(1)
            .map(|a| a.replace("{file}", &host).replace("{line}", &t.line.unwrap_or(1).to_string()).replace("{col}", &t.col.unwrap_or(1).to_string()))
            .collect();
        return background(std::process::Command::new(program).args(args)).spawn().map(drop);
    }
    if let Some(code) = vscode() {
        let mut cmd = std::process::Command::new(code);
        match &t.distro {
            // WSL files open in VS Code's WSL mode, with the Linux path.
            Some(distro) if cfg!(windows) => cmd.args(["--remote", &format!("wsl+{distro}"), "--goto", &t.with_position(&t.shell_path)]),
            _ => cmd.args(["--goto", &t.with_position(&host)]),
        };
        return background(&mut cmd).spawn().map(drop);
    }
    open_path(&host)
}

/// Open a file or folder with whatever the system uses for it.
fn open_path(path: &str) -> std::io::Result<()> {
    #[cfg(windows)]
    let mut cmd = std::process::Command::new("explorer.exe");
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(path).spawn().map(drop)
}

fn open_url(url: &str) {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return;
    }
    #[cfg(windows)]
    let result = std::process::Command::new("explorer.exe").arg(url).spawn();
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(url).spawn();
    #[cfg(not(any(windows, target_os = "macos")))]
    let result = std::process::Command::new("xdg-open").arg(url).spawn();
    if let Err(e) = result {
        log::warn!("could not open {url}: {e}");
    }
}

/// A color per kind of shell, used for tab and menu dots.
fn profile_color(p: &Profile) -> Rgba {
    let hex = match p.kind {
        ProfileKind::PowerShell => 0x5b9cf5,
        ProfileKind::Wsl => 0xf08a4b,
        ProfileKind::GitBash => 0xf05a5a,
        ProfileKind::Cmd => 0x9aa3b5,
        ProfileKind::Unix => 0x8bd17c,
        ProfileKind::User => 0xc49bf5,
    };
    [((hex >> 16) & 0xff) as f32 / 255.0, ((hex >> 8) & 0xff) as f32 / 255.0, (hex & 0xff) as f32 / 255.0, 1.0]
}

/// Decode an embedded PNG into a window icon.
fn load_icon(png_bytes: &[u8]) -> Option<winit::window::Icon> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png_bytes)).read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    buf.truncate(info.buffer_size());
    winit::window::Icon::from_rgba(buf, info.width, info.height).ok()
}

/// Resize direction when the pointer is on the edge of the (frameless) window.
fn resize_direction(window: &Window, x: f32, y: f32, scale: f32) -> Option<ResizeDirection> {
    if window.is_maximized() || window.fullscreen().is_some() {
        return None;
    }
    let size = window.inner_size();
    let (w, h) = (size.width as f32, size.height as f32);
    let edge = (6.0 * scale).max(4.0);
    let (left, right, top, bottom) = (x < edge, x >= w - edge, y < edge, y >= h - edge);
    Some(match (left, right, top, bottom) {
        (true, _, true, _) => ResizeDirection::NorthWest,
        (_, true, true, _) => ResizeDirection::NorthEast,
        (true, _, _, true) => ResizeDirection::SouthWest,
        (_, true, _, true) => ResizeDirection::SouthEast,
        (true, ..) => ResizeDirection::West,
        (_, true, ..) => ResizeDirection::East,
        (_, _, true, _) => ResizeDirection::North,
        (_, _, _, true) => ResizeDirection::South,
        _ => return None,
    })
}

fn shorten_path(path: &str) -> String {
    let home = std::env::var("HOME").ok().or_else(|| std::env::var("USERPROFILE").ok());
    let mut p = path.to_string();
    if let Some(h) = home.filter(|h| !h.is_empty() && path.starts_with(h.as_str())) {
        p = format!("~{}", &path[h.len()..]);
    } else if let Some(rest) = path.strip_prefix("/home/") {
        // WSL paths: /home/<user>/... -> ~/...
        if let Some(i) = rest.find('/') {
            p = format!("~{}", &rest[i..]);
        } else {
            p = "~".into();
        }
    }
    p
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.state.is_some() {
            return;
        }
        let restore = if self.saves_session() { crate::session::load() } else { None };
        if let Some(session) = &restore {
            self.shape = session.shape((self.shape.width, self.shape.height));
        }
        // Every move of the mouse as the device sends it, up to 8,000 a second. nterm goes
        // by the window's own events.
        event_loop.listen_device_events(winit::event_loop::DeviceEvents::Never);
        let attrs = Window::default_attributes()
            .with_title("nterm")
            .with_inner_size(LogicalSize::new(self.shape.width, self.shape.height))
            .with_maximized(self.shape.maximized)
            .with_min_inner_size(LogicalSize::new(MIN_SIZE.0, MIN_SIZE.1))
            // nterm draws its own title bar: tabs and window controls live in it.
            .with_decorations(false)
            .with_window_icon(load_icon(include_bytes!("../../../assets/icon/nterm-64.png")));
        #[cfg(windows)]
        let attrs = {
            use winit::platform::windows::{CornerPreference, WindowAttributesExtWindows};
            attrs
                .with_undecorated_shadow(true)
                .with_corner_preference(CornerPreference::Round)
                .with_taskbar_icon(load_icon(include_bytes!("../../../assets/icon/nterm-256.png")))
        };
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                log::error!("could not create window: {e}");
                event_loop.exit();
                return;
            }
        };
        window.set_ime_allowed(true);

        let renderer = match pollster::block_on(Renderer::new(window.clone(), &self.config)) {
            Ok(r) => r,
            Err(e) => {
                log::error!("could not start the renderer: {e:#}");
                event_loop.exit();
                return;
            }
        };

        self.state = Some(WindowState {
            window,
            renderer,
            tabs: Vec::new(),
            active: 0,
            modifiers: ModifiersState::empty(),
            mouse: PhysicalPosition::new(0.0, 0.0),
            selecting: false,
            drag: None,
            last_click: None,
            hover: None,
            cursor_icon: CursorIcon::Default,
            last_title_click: None,
            last_tab_click: None,
            tab_drag: None,
            theme_preview: None,
            link_since: Instant::now(),
            file_cache: None,
            context: None,
            menu: None,
            search: None,
            agents: None,
            commands: None,
            link: None,
            intro: self.config.window.intro.then(Instant::now),
            toast: None,
            cursor_anim: None,
            blink_epoch: Instant::now(),
            pace: Pacer::new(Instant::now()),
            frames: FrameCount::new(Instant::now()),
            skipped_frames: 0,
            focused: true,
            clipboard: arboard::Clipboard::new().ok(),
            quick: None,
            copy_mode: None,
            scrolled_at: None,
            scroll_drag: None,
            resumed_at: None,
            closed: Vec::new(),
            closed_by: None,
            bell: None,
            pressed: None,
            theme_builder: None,
            side: None,
            theme_discard_warned: false,
        });
        self.register_hotkey();
        if let Some(session) = restore {
            self.restore_session(session);
        }
        if self.state.as_ref().is_some_and(|s| s.tabs.is_empty()) {
            for profile in self.launch.resolve(&self.config, &self.profiles) {
                self.open_profile(profile);
            }
        }
        if self.state.as_ref().is_some_and(|s| s.tabs.is_empty()) {
            log::error!("no shell could be started");
            event_loop.exit();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        // `new_events` doesn't run while Windows moves or resizes the window; this does.
        self.run_timer();
        match event {
            UserEvent::Term(id, ev) => self.handle_term_event(event_loop, id, ev),
            UserEvent::Sysmon | UserEvent::Git => {
                if let Some(s) = self.state.as_mut() {
                    s.pace.ask(if matches!(event, UserEvent::Sysmon) { Cause::Monitor } else { Cause::Panels });
                    s.window.request_redraw();
                }
            }
            UserEvent::ConfigTick => {
                if let Some(state) = self.state.as_mut() {
                    state.pace.tick();
                    if let Some(line) = state.frames.report(Instant::now()) {
                        let panes: Vec<_> = state.tabs.iter().flat_map(|t| &t.slots).map(|s| s.pane.history_size()).collect();
                        log::info!("{line}; {}", crate::logs::memory(nterm_sysmon::private_memory(), nterm_sysmon::heap(), &panes, nterm_git::cached_answers()));
                    }
                }
                self.reload_config();
                self.send_pending();
                self.session_tick += 1;
                if self.session_tick >= crate::session::SAVE_EVERY.as_secs() as u32 {
                    self.session_tick = 0;
                    self.save_session(true);
                }
            }
            UserEvent::ResumeNext => self.send_pending(),
            UserEvent::Toast(msg) => self.toast(msg),
            UserEvent::Hotkey => self.toggle_window(),
            UserEvent::FocusPane(id) => self.focus_pane(id),
            UserEvent::Asked(pane, open, ask) => self.with_answering(pane, |a| a.found(open, ask)),
            UserEvent::AnswerOver(pane, ask) => self.with_answering(pane, |a| a.not_taken(&ask)),
            UserEvent::HistoryResults(generation, hits) => {
                if let Some(state) = self.state.as_mut() {
                    if let Some(search) = state.search.as_mut() {
                        search.history_results(generation, hits);
                    }
                    state.window.request_redraw();
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        use WindowEvent::{CursorMoved, KeyboardInput, ModifiersChanged, MouseInput, MouseWheel};
        if let (Some(state), KeyboardInput { .. } | ModifiersChanged(_) | WindowEvent::Ime(_) | CursorMoved { .. } | MouseInput { .. } | MouseWheel { .. }) = (self.state.as_mut(), &event) {
            state.pace.input();
            if !matches!(event, ModifiersChanged(_) | CursorMoved { .. }) {
                state.pace.used(Instant::now());
            }
        }
        // As in `user_event`. A redraw is that frame already.
        if !matches!(event, WindowEvent::RedrawRequested) {
            self.run_timer();
        }
        match event {
            WindowEvent::CloseRequested => {
                self.save_session(false);
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let Some(state) = self.state.as_mut() {
                    state.renderer.resize(size.width, size.height);
                }
                self.relayout();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(state) = self.state.as_mut() {
                    state.renderer.set_scale(scale_factor as f32);
                }
                self.relayout();
            }
            WindowEvent::Focused(focused) => {
                if let Some(state) = self.state.as_mut() {
                    log::debug!("focus: {focused}");
                    state.focused = focused;
                    // Windows switches between showing the swapchain directly and
                    // compositing it on focus changes; a fresh swapchain avoids black frames.
                    state.renderer.reconfigure();
                    if focused {
                        state.window.request_user_attention(None);
                    }
                    if let Some(tab) = state.tabs.get(state.active) {
                        let mut term = tab.pane().term.lock();
                        term.is_focused = focused;
                        // Focus reporting (CSI I / CSI O) for apps that ask for it.
                        if term.mode().contains(TermMode::FOCUS_IN_OUT) {
                            tab.pane().write(if focused { &b"\x1b[I"[..] } else { &b"\x1b[O"[..] });
                        }
                    }
                    state.window.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                if let Some(state) = self.state.as_mut() {
                    state.modifiers = cmd_as_ctrl(mods.state());
                    Self::update_link(state, self.config.links.file_paths);
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.note_keys(&event);
                self.handle_key(event_loop, event);
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                if let Some(state) = self.state.as_mut() {
                    // Typing as much as a key press is, so its echo is drawn as soon.
                    state.blink_epoch = Instant::now();
                    // Giving up on a word commits nothing.
                    if !text.is_empty()
                        && let Some(tab) = state.tabs.get_mut(state.active)
                        && tab.write_input(text.into_bytes())
                    {
                        self.toast(NOT_RESUMED);
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => self.handle_mouse_move(position),
            WindowEvent::CursorLeft { .. } => {
                if let Some(state) = self.state.as_mut()
                    && state.hover.take().is_some() {
                        state.window.request_redraw();
                    }
            }
            WindowEvent::MouseInput { state: btn_state, button, .. } => {
                self.handle_mouse_button(event_loop, button, btn_state == ElementState::Pressed)
            }
            WindowEvent::MouseWheel { delta, .. } => self.handle_wheel(delta),
            WindowEvent::DroppedFile(path) => self.drop_file(&path),
            WindowEvent::RedrawRequested => self.render(),
            _ => {}
        }
    }

    fn new_events(&mut self, _event_loop: &ActiveEventLoop, _cause: StartCause) {
        if let Some(state) = self.state.as_mut() {
            state.pace.timer_runs();
        }
        // Whatever woke us, the timer may have run out meanwhile.
        self.run_timer();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // The panes of every tab, minimized too. Nothing of it shows.
        if let Some(state) = self.state.as_mut() {
            let panes = state.tabs.iter_mut().flat_map(|t| &mut t.slots).map(|s| &mut s.pane);
            state.pace.chores(state.drag.is_some(), panes, Instant::now());
        }
        match self.state.as_ref().and_then(|s| s.pace.deadline()) {
            Some(at) => event_loop.set_control_flow(ControlFlow::WaitUntil(at)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

#[cfg(test)]
mod tests {
    /// Enter in a prompt runs the entry built from the typed text: a token must
    /// not be fuzzy-matched against "Log in to Vault with this token".
    #[test]
    fn prompt_entries_ignore_the_query() {
        use crate::commands::{Command, filter};
        let cmds = vec![Command::new("Log in to Vault with this token", "Enter", super::Action::VaultToken("hvs.x9".into()))];
        let palette = super::PaletteState { query: "hvs.x9".into(), prompt: Some(super::Prompt::VaultToken), ..Default::default() };
        assert_eq!(filter(&cmds, palette.filter()).len(), 1);
        let palette = super::PaletteState { query: "theme".into(), ..Default::default() };
        assert_eq!(palette.filter(), "theme");
    }

    use super::*;

    #[test]
    fn parses_launch_args() {
        let args = ["-p", "Ubuntu", "-e", "claude", "--resume"].map(String::from);
        let l = Launch::from_args(args.into_iter()).unwrap();
        assert_eq!(l.profiles, ["Ubuntu"]);
        assert_eq!(l.exec, Some(vec!["claude".to_string(), "--resume".to_string()]));
    }

    #[test]
    fn exec_runs_inside_wsl() {
        let profiles = vec![Profile {
            name: "Ubuntu".into(),
            command: "wsl.exe".into(),
            args: vec!["-d".into(), "Ubuntu".into()],
            kind: ProfileKind::Wsl,
            ..Default::default()
        }];
        let l = Launch { profiles: vec!["ubuntu".into()], exec: Some(vec!["htop".into()]), claude_hooks: None, render_demo: None, test_notification: false };
        let p = l.resolve(&Config::default(), &profiles).remove(0);
        assert_eq!(p.command, "wsl.exe");
        assert_eq!(p.args, ["-d", "Ubuntu", "--", "htop"]);
    }

    #[test]
    fn a_click_reaches_the_side_panel_only_where_it_shows() {
        let r = |x: f32, y: f32, w: f32, h: f32| Rect { x, y, w, h };
        let layout = Layout {
            width: 1280.0, height: 800.0, scale: 1.0, cell_w: 7.0, cell_h: 14.0, tab_bar: r(0.0, 0.0, 1280.0, 40.0), status: r(0.0, 776.0, 1280.0, 24.0),
            grid: r(0.0, 40.0, 880.0, 736.0), content: r(0.0, 40.0, 880.0, 736.0), side: r(880.0, 40.0, 400.0, 736.0), cols: 125, lines: 52,
        };
        let over = |popup, search, y| over_side(popup, search, &layout, 1000.0, y);
        assert_eq!((over(false, None, 60.0), over(false, None, 400.0)), (Over::Nothing, Over::Nothing));
        // The bar hides the top, the history's results nearly everything.
        assert_eq!((over(false, Some(false), 60.0), over(false, Some(false), 400.0)), (Over::Search, Over::Nothing));
        assert_eq!((over(false, Some(true), 60.0), over(false, Some(true), 400.0)), (Over::Search, Over::Search));
        assert_eq!((over(true, None, 400.0), over(true, Some(true), 400.0)), (Over::Popup, Over::Popup));
    }

    #[test]
    fn a_quiet_session_is_still_resumed() {
        use nterm_claude::protocol::encode_payload;
        let start = SystemTime::now();
        let mut claude = None;
        let events = [r#"{"hook_event_name":"UserPromptSubmit","session_id":"abc","cwd":"/src/app","prompt":"build it","permission_mode":"acceptEdits"}"#];
        crate::claude::apply_payloads(&mut claude, events.iter().map(|e| encode_payload(e.as_bytes())).collect(), start);
        let shell = Profile { name: "Ubuntu".into(), kind: ProfileKind::Wsl, ..Default::default() };
        let id = |claude: &Option<nterm_claude::ClaudeSession>| match saved_pane(&shell, Some("/home/me".into()), claude.as_ref()) {
            SavedNode::Pane { claude, cwd, mode, .. } => (claude, cwd, mode),
            _ => unreachable!(),
        };
        let saved = (Some("abc".to_string()), Some("/src/app".to_string()), Some("acceptEdits".to_string()));
        assert_eq!(id(&claude), saved);
        crate::claude::expire(&mut claude, start + Duration::from_secs(3 * 3600));
        assert_eq!(id(&claude), saved);
        // One that ended isn't.
        crate::claude::apply_payloads(&mut claude, vec![encode_payload(br#"{"hook_event_name":"SessionEnd","session_id":"abc"}"#)], start);
        assert_eq!(id(&claude), (None, Some("/home/me".into()), None));
    }

    #[test]
    fn finds_wsl_distro() {
        let p = Profile {
            kind: ProfileKind::Wsl,
            args: vec!["-d".into(), "Ubuntu-24.04".into(), "--cd".into(), "~".into()],
            ..Default::default()
        };
        assert_eq!(wsl_distro(&p).as_deref(), Some("Ubuntu-24.04"));
    }

    #[test]
    fn linux_paths_saved_by_powershell_reopen_in_wsl() {
        let shell = |name: &str, kind| Profile { name: name.into(), kind, ..Default::default() };
        let wsl = |d: &str| Profile { name: d.into(), kind: ProfileKind::Wsl, args: vec!["-d".into(), d.into(), "--cd".into(), "~".into()], ..Default::default() };
        let profiles = vec![shell("Windows PowerShell", ProfileKind::PowerShell), wsl("Ubuntu"), wsl("Debian"), shell("Git Bash", ProfileKind::GitBash)];
        let r = |saved, cwd, distro| restore_profile(&profiles, saved, cwd, distro, 0, 1);
        // `wsl` typed into PowerShell: back into WSL, the distro Claude reported if known.
        assert_eq!(r("Windows PowerShell", Some("/home/me/src"), None), 1);
        assert_eq!(r("Windows PowerShell", Some("/home/me/src"), Some("debian")), 2);
        // Everything else stays as it was.
        assert_eq!(r("Windows PowerShell", Some(r"C:\Users\me"), None), 0);
        assert_eq!(r("Windows PowerShell", None, None), 0);
        assert_eq!(r("Git Bash", Some("/c/Users/me"), None), 3);
        assert_eq!(r("Debian", Some("/home/me"), Some("Ubuntu")), 2);
        // No WSL profile to go to.
        assert_eq!(restore_profile(&profiles[..1], "Windows PowerShell", Some("/home/me"), None, 0, 0), 0);
    }

    #[test]
    fn shortens_wsl_home() {
        assert_eq!(shorten_path("/home/someone/src/app"), "~/src/app");
        assert_eq!(shorten_path("/etc"), "/etc");
    }

    #[test]
    fn news_from_a_pane_is_never_dropped() {
        // Another tab, or another pane of this one: a toast, and the tab's dot.
        assert_eq!(route(true, false, true), Route { toast: true, dot: true });
        assert_eq!(route(true, true, false), Route { toast: true, dot: true });
        // The pane you're typing in: only the toast.
        assert_eq!(route(true, true, true), Route { toast: true, dot: false });
        // In another window: the dot waits in nterm, whatever the settings allow outside.
        for (tab, pane) in [(true, true), (true, false), (false, true)] {
            assert_eq!(route(false, tab, pane), Route { toast: false, dot: true });
        }
    }

    #[test]
    fn toasts_for_notifications_name_the_tab() {
        assert_eq!(asked_toast("Build", "done in 3s", "api", false), "Build: done in 3s · api");
        assert_eq!(asked_toast("", "Tests passed", "api", false), "Tests passed · api");
        assert_eq!(asked_toast("Build", "", "api", false), "Build · api");
        assert_eq!(asked_toast("", "Tests passed", "api", true), "api: Tests passed");
        assert_eq!(asked_toast("Build", "done in 3s", "api", true), "Build: done in 3s");
    }

    #[test]
    fn started_for_one_thing() {
        let plain = |args: &[&str]| Launch::from_args(args.iter().map(|a| a.to_string())).unwrap().is_plain();
        assert!(plain(&[]));
        assert!(!plain(&["-p", "Ubuntu"]));
        assert!(!plain(&["-e", "htop"]));
    }

    /// A pane restored from `saved`, running a shell that prints `script`.
    #[cfg(unix)]
    fn restored(saved: &SavedNode, script: &str) -> Slot {
        let profile = Profile { name: "sh".into(), command: "/bin/sh".into(), args: vec!["-c".into(), format!("{script}; exec cat")], ..Default::default() };
        let size = GridSize { cols: 80, lines: 10, cell_width: 8, cell_height: 16 };
        let mut slot = Slot::new(Pane::spawn(1, &profile, size, 100, false, Arc::new(|_, _| {})).unwrap());
        slot.restore(saved, true);
        slot
    }

    #[cfg(unix)]
    fn wait_for(slot: &Slot, what: impl Fn(&nterm_term::Signals) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !what(&slot.pane.signals.lock()) {
            assert!(Instant::now() < deadline, "the shell never got there");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    fn payload(json: &str) -> String {
        nterm_claude::protocol::encode_payload(json.as_bytes())
    }

    #[cfg(unix)]
    fn saved_claude() -> SavedNode {
        SavedNode::Pane { profile: "sh".into(), cwd: Some("/src/api".into()), claude: Some("abc-1".into()), distro: Some("Debian".into()), mode: Some("plan".into()), tries: 0 }
    }

    #[cfg(unix)]
    #[test]
    fn a_restored_session_is_saved_until_claude_reports_in() {
        let mut slot = restored(&saved_claude(), "printf '\\033]133;A\\007$ \\033]7;file://h/home/me\\007'");
        // Before its command is typed, and after, wherever the shell started.
        assert_eq!(slot.saved(true), saved_claude());
        wait_for(&slot, |s| s.cwd.is_some());
        slot.send_pending();
        assert!(slot.pending.is_none());
        slot.send_pending();
        assert_eq!(slot.saved(true), saved_claude());
        // Claude starts, under a new id: that one is saved from here on.
        let hook = payload(r#"{"hook_event_name":"SessionStart","session_id":"new-2","cwd":"/src/web"}"#);
        slot.pane.signals.lock().claude.push(hook);
        slot.sync_claude(SystemTime::now());
        let SavedNode::Pane { claude, cwd, .. } = slot.saved(true) else { unreachable!() };
        assert_eq!((claude.as_deref(), cwd.as_deref()), (Some("new-2"), Some("/src/web")));
        // It ended: nothing to resume.
        let hook = payload(r#"{"hook_event_name":"SessionEnd","session_id":"new-2"}"#);
        slot.pane.signals.lock().claude.push(hook);
        slot.sync_claude(SystemTime::now());
        assert!(matches!(slot.saved(true), SavedNode::Pane { claude: None, .. }));
    }

    #[test]
    fn the_key_that_closed_a_pane_is_done() {
        use winit::keyboard::KeyCode;
        let (q, x) = (PhysicalKey::Code(KeyCode::KeyQ), PhysicalKey::Code(KeyCode::KeyX));
        let mut closed_by = Some(q);
        assert!(still_held(&mut closed_by, q, true, true));
        assert!(!still_held(&mut closed_by, x, true, false), "another key types");
        assert!(still_held(&mut closed_by, q, false, false), "released");
        assert!(!still_held(&mut closed_by, q, true, false), "a new press types");
        assert!(!still_held(&mut closed_by, q, false, false));
        assert!(is_modifier(&Key::Named(NamedKey::Control)) && !is_modifier(&Key::Named(NamedKey::Enter)));
    }

    #[cfg(unix)]
    #[test]
    fn a_viewer_is_replaced_in_place_and_not_saved() {
        let shell = |cwd: &str| SavedNode::Pane { profile: "sh".into(), cwd: Some(cwd.into()), claude: None, distro: None, mode: None, tries: 0 };
        let pane = |id: PaneId, viewer: bool| {
            let mut slot = restored(&shell(&format!("/{id}")), "");
            slot.pane.id = id;
            slot.viewer = viewer;
            slot
        };
        let mut tab = Tab::new(pane(1, false));
        assert!(tab.replace_viewer(pane(2, true)).is_err(), "nothing to replace");
        tab.tree.split(1, 2, Dir::Right);
        tab.slots.push(pane(2, true));
        tab.focus = 0;
        assert_eq!(tab.replace_viewer(pane(3, true)).ok(), Some(2));
        assert_eq!((tab.tree.leaves(), tab.slots.len(), tab.pane().id), (vec![1, 3], 2, 3));
        let saved = tab.saved(true);
        assert_eq!((saved.tree, saved.focus), (shell("/1"), 0));
    }

    #[cfg(unix)]
    #[test]
    fn nothing_is_typed_into_a_viewer() {
        let shell = SavedNode::Pane { profile: "sh".into(), cwd: None, claude: None, distro: None, mode: None, tries: 0 };
        // It says no more than a shell without integration does, and still runs.
        let mut slot = restored(&shell, "printf '\\033]7;file://h/src\\007'");
        wait_for(&slot, |s| s.cwd.is_some());
        assert!(slot.ready() && slot.run("git status"));
        slot.viewer = true;
        assert!(!slot.ready() && !slot.run("git stash"));
        assert_eq!(slot.closing_hint(), None, "keys go to the pager");
        slot.pane.exited = true;
        assert!(!slot.ready());
        assert_eq!(slot.closing_hint(), Some("press any key to close"));
        slot.viewer = false;
        assert_eq!(slot.closing_hint(), None);
        // Nor into Claude Code, where the shell says nothing about its prompts.
        slot.pane.exited = false;
        slot.pane.signals.lock().claude.push(payload(r#"{"hook_event_name":"SessionStart","session_id":"a"}"#));
        slot.sync_claude(SystemTime::now());
        assert!(!slot.run("git stash"));
    }

    #[test]
    fn badges_at_the_right_end_of_the_status_bar() {
        let bar = Rect { x: 0.0, y: 700.0, w: 1000.0, h: 30.0 };
        // From the right: a margin of 12, 10 cells, a gap of 18, 6 cells.
        let texts = ["◐ my-theme".to_string(), "1 done".to_string()];
        let at = |x, y| right_badge_at(bar, 1.0, 10.0, &texts, x, y);
        assert_eq!([995.0, 900.0, 885.0].map(|x| at(x, 710.0)), [Some(0); 3]);
        assert_eq!([870.0, 815.0].map(|x| at(x, 710.0)), [Some(1); 2]);
        assert_eq!((at(790.0, 710.0), at(900.0, 600.0)), (None, None));
    }

    /// Claude Code runs in a shell that says `then` afterwards, and is never heard again.
    #[cfg(unix)]
    fn silent_claude(then: &str) -> Slot {
        silent_claude_in("\\033]133;C\\007", then)
    }

    /// The same, in a shell that marks the start of a command with `start`.
    #[cfg(unix)]
    fn silent_claude_in(start: &str, then: &str) -> Slot {
        let hook = payload(r#"{"hook_event_name":"UserPromptSubmit","session_id":"abc-1","cwd":"/src/api","prompt":"go"}"#);
        let script = format!("printf '\\033]133;A\\007$ {start}'; printf '\\033]777;%s\\007' '{hook}'; printf '{then}\\033]0;end\\007\\033]7;file://h/home/me\\007'");
        let shell = SavedNode::Pane { profile: "sh".into(), cwd: None, claude: None, distro: None, mode: None, tries: 0 };
        let mut slot = restored(&shell, &script);
        wait_for(&slot, |s| s.cwd.is_some());
        slot.sync_claude(SystemTime::now());
        slot
    }

    #[cfg(unix)]
    #[test]
    fn a_killed_claude_ends_with_its_command() {
        let resumes = |slot: &Slot| matches!(slot.saved(true), SavedNode::Pane { claude: Some(_), .. });
        let mut slot = silent_claude("\\033]133;D;137\\007\\033]133;A\\007$ ");
        assert_eq!(slot.claude.as_ref().unwrap().status, nterm_claude::Status::Ended);
        assert!(!resumes(&slot));
        slot.sync_claude(SystemTime::now() + Duration::from_secs(30));
        assert!(slot.claude.is_none());
        // Still going, in a shell that marks nothing more, or suspended: it stays.
        for then in ["", "\\033]133;D;148\\007\\033]133;A\\007$ ", "\\033]133;D;148\\007\\033]133;A\\007$ \\033]133;C\\007\\033]133;D;0\\007\\033]133;A\\007$ "] {
            let mut slot = silent_claude(then);
            slot.sync_claude(SystemTime::now() + Duration::from_secs(3600));
            assert!(slot.claude.as_ref().is_some_and(|c| c.status == nterm_claude::Status::Working) && resumes(&slot), "{then}");
        }
    }

    /// fish sends these marks by itself, also when Ctrl+Z suspends the command: the
    /// code is that of the one before.
    #[cfg(unix)]
    #[test]
    fn a_claude_suspended_in_fish_stays() {
        for code in [0, 1, 137] {
            let slot = silent_claude_in("\\033]133;C;cmdline_url=claude\\007", &format!("\\033]133;D;{code}\\007\\033]133;A;special_key=1\\007> "));
            assert_eq!(slot.claude.as_ref().unwrap().status, nterm_claude::Status::Working, "{code}");
            assert!(matches!(slot.saved(true), SavedNode::Pane { claude: Some(_), .. }), "{code}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_resume_that_takes_long_is_not_given_up() {
        // The shell says it runs the resume command, and Claude never gets anywhere.
        let mut node = saved_claude();
        for _ in 0..4 {
            let mut slot = restored(&node, "printf '\\033]133;A\\007$ \\033]7;file://h/home/me\\007'; read x; printf '\\033]133;C\\007'");
            wait_for(&slot, |s| s.cwd.is_some());
            slot.send_pending();
            wait_for(&slot, |s| s.command_started.is_some());
            slot.resuming.as_mut().unwrap().typed.as_mut().unwrap().at -= Duration::from_secs(61);
            slot.send_pending();
            node = slot.saved(true);
            assert_eq!(node, saved_claude());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_resume_that_failed_is_not_saved_again() {
        // `read` takes the resume command; then the shell says it failed.
        let mut slot = restored(&saved_claude(), "printf '\\033]133;A\\007$ '; read x; printf '\\033]133;C\\007\\033]133;D;1\\007\\033]133;A\\007$ '");
        slot.pending.as_mut().unwrap().1 -= crate::session::SHELL_TAKES;
        // Typed before the slow shell shows its first prompt, which isn't a failure.
        slot.send_pending();
        assert!(slot.pending.is_none());
        assert_eq!(slot.saved(true), saved_claude());
        wait_for(&slot, |s| s.prompts == 2);
        slot.send_pending();
        // The shell never said where it is, so it stays where it was restored.
        assert_eq!(slot.saved(true), SavedNode::Pane { profile: "sh".into(), cwd: Some("/src/api".into()), claude: None, distro: None, mode: None, tries: 0 });
    }

    /// Tabs of one pane each, with this saved in it, and their shells up.
    #[cfg(unix)]
    fn restored_tabs(n: usize, script: &str) -> Vec<Tab> {
        let mut tabs: Vec<Tab> = (0..n).map(|_| Tab::new(restored(&saved_claude(), script))).collect();
        for (i, tab) in tabs.iter_mut().enumerate() {
            wait_for(&tab.slots[0], |s| s.cwd.is_some());
            tab.slots[0].pane.id = i as PaneId;
            tab.tree = Node::Leaf(i as PaneId);
        }
        tabs
    }

    /// The text on a pane's screen.
    #[cfg(unix)]
    fn screen(slot: &Slot) -> String {
        let term = slot.pane.term.lock();
        let line = |l| (0..term.columns()).map(|c| term.grid()[Line(l)][Column(c)].c).collect::<String>();
        (0..term.screen_lines() as i32).map(|l| line(l).trim_end().to_string()).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n")
    }

    #[cfg(unix)]
    fn wait_until(what: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !what() {
            assert!(Instant::now() < deadline, "it never got there");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn restored_sessions_are_resumed_one_by_one() {
        let mut tabs = restored_tabs(4, "printf '\\033]7;file://h/home/me\\007'");
        let waiting = |tabs: &[Tab]| tabs.iter().enumerate().filter(|(_, t)| t.slots[0].waits_to_resume()).map(|(i, _)| i).collect::<Vec<_>>();
        let (t0, mut last) = (Instant::now(), None);
        let mut left = Vec::new();
        for ms in [0, 500, 1000, 1999, 2000, 3000, 4000] {
            send_queued(&mut tabs, 2, &mut last, t0 + Duration::from_millis(ms));
            left.push(waiting(&tabs));
            // Closing the window at any moment loses none of them.
            assert!(tabs.iter().all(|t| t.saved(true).tree == saved_claude()));
        }
        assert_eq!(left, [vec![0, 1, 3], vec![0, 1, 3], vec![1, 3], vec![1, 3], vec![3], vec![], vec![]]);
        for tab in &tabs {
            wait_until(|| screen(&tab.slots[0]).contains("claude --resume abc-1"));
        }
    }

    /// WSL that still has to boot: commands typed before the shells read would all wait in
    /// them, and run at once.
    #[cfg(unix)]
    #[test]
    fn shells_that_boot_slowly_are_resumed_one_by_one_too() {
        let script = "echo booting; read booted; printf '$ '; read x; echo started";
        let mut tabs: Vec<Tab> = (0..3).map(|_| Tab::new(restored(&saved_claude(), script))).collect();
        for (i, tab) in tabs.iter_mut().enumerate() {
            tab.slots[0].pane.id = i as PaneId;
            tab.tree = Node::Leaf(i as PaneId);
            tab.slots[0].pending.as_mut().unwrap().1 -= Duration::from_secs(5);
            wait_until(|| screen(&tab.slots[0]).contains("booting"));
        }
        let (t0, mut last) = (Instant::now(), None);
        assert!(!send_queued(&mut tabs, 0, &mut last, t0), "none of them reads yet");
        for tab in &tabs {
            tab.slots[0].pane.write(&b"\r"[..]);
            wait_until(|| tab.slots[0].shell_is_up());
        }
        for i in 0..3 {
            assert!(send_queued(&mut tabs, 0, &mut last, t0 + i as u32 * RESUME_EVERY));
            wait_until(|| screen(&tabs[i].slots[0]).contains("started"));
            assert!(tabs[i + 1..].iter().all(|t| !screen(&t.slots[0]).contains("claude")));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_paste_that_drops_a_resume_says_so() {
        let mut tab = restored_tabs(1, "printf '\\033]7;file://h/home/me\\007'").remove(0);
        let done = || Some("Pasted the screenshot".to_string());
        assert_eq!(tab.paste("/tmp/a.png ", done()).as_deref(), Some(NOT_RESUMED));
        assert!(!tab.slots[0].waits_to_resume());
        assert_eq!(tab.paste("/tmp/b.png ", done()), done());
        assert_eq!(tab.paste("ls", None), None);
        // Nothing gets into a read-only pane, so nothing was pasted.
        tab.slots[0].read_only = true;
        assert!(tab.paste("/tmp/c.png ", done()).is_some_and(|m| m.contains("read-only")));
        wait_until(|| screen(&tab.slots[0]).contains("b.png ls"));
        assert!(!screen(&tab.slots[0]).contains("c.png"));
    }

    /// What nterm types for another reason doesn't wait, nor hold up a resume.
    #[cfg(unix)]
    #[test]
    fn other_tabs_open_while_sessions_wait() {
        let mut tabs = restored_tabs(3, "printf '\\033]7;file://h/home/me\\007'");
        // A tab opened by hand: "Shell" of an instance, say.
        tabs[2].slots[0].resuming = None;
        tabs[2].slots[0].pending = Some(("a32 shell x\r".into(), Instant::now()));
        let (t0, mut last) = (Instant::now(), None);
        assert!(send_queued(&mut tabs, 2, &mut last, t0));
        assert_eq!([0, 1, 2].map(|i: usize| tabs[i].slots[0].pending.is_none()), [true, false, true]);
        // The one you go to is next.
        tabs.extend(restored_tabs(1, "printf '\\033]7;file://h/home/me\\007'"));
        tabs[3].slots[0].pane.id = 3;
        assert!(send_queued(&mut tabs, 3, &mut last, t0 + RESUME_EVERY));
        assert_eq!([1, 3].map(|i: usize| tabs[i].slots[0].waits_to_resume()), [true, false]);
        // A shell that exited has no turn, but its session is still saved.
        tabs[1].slots[0].pane.exited = true;
        assert!(!send_queued(&mut tabs, 3, &mut last, t0 + 2 * RESUME_EVERY));
        assert_eq!(tabs[1].saved(true).tree, saved_claude());
    }

    #[cfg(unix)]
    #[test]
    fn a_line_you_began_is_not_resumed_into() {
        let mut tabs = restored_tabs(2, "printf '\\033]7;file://h/home/me\\007'");
        let mut last = None;
        // Neither the terminal's own answers nor a key let go count.
        tabs[0].slots[0].pane.write(&b"\x1b[I"[..]);
        tabs[0].write_release(b"\x1b[97;1:3u".to_vec());
        assert!(tabs[0].slots[0].waits_to_resume());
        assert_eq!((tabs[0].resume_note().as_deref(), tabs[0].label()), (Some(RESUMING), RESUMING));
        assert!(tabs[0].write_input(b"echo half-typed ".to_vec()), "says so");
        assert!(!tabs[0].write_input(b"more".to_vec()), "once");
        assert_eq!((tabs[0].resume_note(), tabs[0].label()), (None, "sh"));
        for s in 0..4 {
            send_queued(&mut tabs, 0, &mut last, Instant::now() + s * RESUME_EVERY);
        }
        wait_until(|| screen(&tabs[1].slots[0]).contains("claude") && screen(&tabs[0].slots[0]).contains("more"));
        let line = screen(&tabs[0].slots[0]);
        assert!(line.ends_with("echo half-typed more") && !line.contains("claude"), "{line}");
        // The next start resumes it, and this wasn't a failure.
        tabs[0].slots[0].send_pending();
        assert_eq!(tabs[0].saved(true).tree, saved_claude());
    }

    #[cfg(unix)]
    #[test]
    fn input_to_several_panes_and_panel_commands_come_first_too() {
        let prompt = "printf '\\033]133;A\\007$ \\033]7;file://h/home/me\\007'";
        let mut tab = Tab::new(restored(&saved_claude(), prompt));
        tab.slots.push(restored(&saved_claude(), prompt));
        tab.slots.iter().for_each(|s| wait_for(s, |s| s.cwd.is_some()));
        // Only the focused pane gets it, and the other one says that it waits.
        assert!(tab.write_input(b"x".to_vec()));
        assert_eq!([0, 1].map(|i: usize| tab.slots[i].waits_to_resume()), [false, true]);
        assert_eq!(tab.resume_note(), Some(format!("{RESUMING} · pane 2")));
        tab.broadcast = true;
        assert!(tab.write_input(b"y".to_vec()));
        assert!(!tab.slots[1].waits_to_resume());

        let mut slot = restored(&saved_claude(), prompt);
        wait_for(&slot, |s| s.cwd.is_some());
        assert!(slot.ready() && slot.run("git fetch"));
        assert!(!slot.waits_to_resume());
        assert_eq!(slot.saved(true), saved_claude());
        // Once the resume command is typed, nothing else is until it's over.
        let mut slot = restored(&saved_claude(), prompt);
        wait_for(&slot, |s| s.cwd.is_some());
        slot.send_pending();
        assert!(!slot.ready() && !slot.run("git fetch"));
    }

    /// A pane whose resumed Claude is on the screen and has told nterm nothing. The next
    /// Enter makes it leave.
    #[cfg(unix)]
    fn resumed_in_silence() -> Slot {
        let mut slot = restored(&saved_claude(), "printf '\\033]7;file://h/home/me\\007'; read x; printf '\\033[?1049h'; read y; printf '\\033[?1049l'; read z; printf '\\033[?1049h'");
        wait_for(&slot, |s| s.cwd.is_some());
        slot.sync_claude(SystemTime::now());
        assert!(slot.claude.is_none(), "not before it's there");
        slot.send_pending();
        wait_until(|| slot.on_alt_screen());
        assert!(slot.resumed_news(), "worth a redraw, once");
        slot.sync_claude(SystemTime::now());
        assert!(!slot.resumed_news());
        slot
    }

    #[cfg(unix)]
    #[test]
    fn a_resumed_claude_is_listed_before_it_reports_in() {
        let mut slot = resumed_in_silence();
        let c = slot.claude.as_ref().expect("listed");
        assert_eq!((c.session_id.as_deref(), c.cwd.as_deref(), c.permission_mode.as_deref()), (Some("abc-1"), Some("/src/api"), Some("plan")));
        assert_eq!((c.status, crate::claude::mark(c)), (nterm_claude::Status::Idle, Some(ClaudeMark::Idle)));
        assert_eq!(crate::claude::outdated_hooks(c, &Default::default(), true), None);
        // The git panel finds its folder, and types nothing there.
        assert_eq!(pane_dir(&slot, None).unwrap().0, "/src/api");
        assert!(!slot.ready());
        // However many starts end like this, none counts as a failure.
        slot.resuming.as_mut().unwrap().typed.as_mut().unwrap().at -= Duration::from_secs(61);
        assert_eq!(slot.saved(true), saved_claude());
        slot.sync_claude(SystemTime::now());
        assert!(slot.provisional && slot.resuming.is_some());

        // The first event says how it really is.
        slot.pane.signals.lock().claude.push(payload(r#"{"hook_event_name":"UserPromptSubmit","session_id":"new-2","cwd":"/src/web","prompt":"go"}"#));
        let later = SystemTime::now() + Duration::from_secs(60);
        slot.sync_claude(later);
        let c = slot.claude.as_ref().unwrap();
        assert_eq!((c.session_id.as_deref(), c.started_at, c.permission_mode.as_deref()), (Some("new-2"), later, None));
        assert!(!slot.provisional && slot.resuming.is_none());
        // Leaving the screen says nothing about that one.
        slot.type_input(b"\r".to_vec());
        wait_until(|| !slot.on_alt_screen());
        slot.sync_claude(later);
        assert!(slot.claude.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_silent_claude_that_leaves_is_forgotten() {
        let mut slot = resumed_in_silence();
        // Typing to Claude changes nothing, until it's gone.
        slot.type_input(b"\r".to_vec());
        wait_until(|| !slot.on_alt_screen());
        slot.sync_claude(SystemTime::now());
        assert!(slot.claude.is_none() && !slot.provisional);
        assert_eq!(slot.saved(true), saved_claude());
        // vim, or whatever comes next, isn't Claude.
        slot.type_input(b"\r".to_vec());
        wait_until(|| slot.on_alt_screen());
        slot.sync_claude(SystemTime::now());
        assert!(slot.claude.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_program_you_start_after_a_failed_resume_is_not_claude() {
        let mut slot = restored(&saved_claude(), "printf '\\033]7;file://h/home/me\\007'; read x; echo no such session; read y; printf '\\033[?1049h'");
        wait_for(&slot, |s| s.cwd.is_some());
        slot.send_pending();
        wait_until(|| screen(&slot).contains("no such session"));
        slot.type_input(b"vim\r".to_vec());
        wait_until(|| slot.on_alt_screen());
        slot.sync_claude(SystemTime::now());
        assert!(slot.claude.is_none());
    }
}
