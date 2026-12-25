//! Terminal panes: a shell on a PTY (ConPTY on Windows) feeding an alacritty_terminal grid.

pub mod history;
pub mod osc;
pub mod rows;
mod tee;

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener, Notify, OnResize, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, Msg, Notifier};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{self, Term, TermMode};
use alacritty_terminal::tty;
use anyhow::{Context, Result};
use nterm_config::Profile;
use parking_lot::Mutex;

pub use alacritty_terminal;
pub use osc::{PROMPT_URI, Progress, Signals};
use rows::{RowCopier, SETTLED, SLICE, Slice};

pub type PaneId = u64;

/// Where pane events go; the app turns them into window events.
pub type EventSink = Arc<dyn Fn(PaneId, Event) + Send + Sync>;

#[derive(Clone)]
pub struct Listener {
    id: PaneId,
    sink: EventSink,
    /// A wake-up is on its way that nobody has seen yet.
    woken: Arc<AtomicBool>,
}

impl EventListener for Listener {
    /// One wake-up stands for all the output until [`Pane::woke`]. Windows holds 10,000
    /// messages for the window and drops the rest, which a busy program could get to
    /// while the window waits for the display.
    fn send_event(&self, event: Event) {
        if matches!(event, Event::Wakeup) && self.woken.swap(true, Ordering::AcqRel) {
            return;
        }
        (self.sink)(self.id, event);
    }
}

/// Grid size in cells plus the cell size in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridSize {
    pub cols: usize,
    pub lines: usize,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.lines
    }
    fn screen_lines(&self) -> usize {
        self.lines
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

impl GridSize {
    fn window_size(&self) -> WindowSize {
        WindowSize {
            num_lines: self.lines as u16,
            num_cols: self.cols as u16,
            cell_width: self.cell_width,
            cell_height: self.cell_height,
        }
    }
}

pub struct Pane {
    pub id: PaneId,
    pub term: Arc<FairMutex<Term<Listener>>>,
    pub profile: Profile,
    pub title: Option<String>,
    /// Progress and cwd reported by the shell through OSC sequences.
    pub signals: Arc<Mutex<Signals>>,
    /// The shell's process id, for the resource monitor.
    pub pid: Option<u32>,
    pub exited: bool,
    woken: Arc<AtomicBool>,
    notifier: Notifier,
    size: GridSize,
    /// The last change of width, until the rows were copied after it (see [`rows`]).
    widened: Option<(Instant, RowCopier)>,
}

impl Pane {
    pub fn spawn(
        id: PaneId,
        profile: &Profile,
        size: GridSize,
        scrollback: usize,
        history: bool,
        sink: EventSink,
    ) -> Result<Self> {
        let mut env = profile.env.clone();
        env.insert("TERM_PROGRAM".into(), "nterm".into());
        env.insert("TERM_PROGRAM_VERSION".into(), env!("CARGO_PKG_VERSION").into());
        env.insert("COLORTERM".into(), "truecolor".into());
        // Windows env vars don't reach WSL unless listed in WSLENV; nterm's Claude Code hook
        // looks at TERM_PROGRAM to know it's running inside nterm.
        // The profile's own variables go through too (secrets for one tab, say).
        let mut wslenv = std::env::var("WSLENV").unwrap_or_default();
        let mut pass: Vec<&str> = vec!["TERM_PROGRAM", "TERM_PROGRAM_VERSION", "COLORTERM", "NTERM_CLAUDE"];
        pass.extend(profile.env.keys().map(String::as_str).filter(|k| *k != "WSLENV"));
        for var in pass {
            if !wslenv.split(':').any(|v| v.split('/').next() == Some(var)) {
                if !wslenv.is_empty() {
                    wslenv.push(':');
                }
                wslenv.push_str(var);
            }
        }
        env.insert("WSLENV".into(), wslenv);

        let options = tty::Options {
            shell: Some(tty::Shell::new(profile.command.clone(), profile.args.clone())),
            working_directory: profile.cwd.clone(),
            drain_on_exit: true,
            env,
            #[cfg(windows)]
            escape_args: true,
        };

        let pty = tty::new(&options, size.window_size(), id)
            .with_context(|| format!("starting {}", profile.command))?;

        #[cfg(windows)]
        let pid = pty.child_watcher().pid().map(|p| p.get());
        #[cfg(not(windows))]
        let pid = Some(pty.child().id());

        let woken = Arc::new(AtomicBool::new(false));
        let listener = Listener { id, sink, woken: woken.clone() };
        let signals = Arc::new(Mutex::new(Signals::default()));
        let history = history.then(|| history::HistoryWriter::create(id, &profile.name));
        let pty = tee::TeePty::new(pty, signals.clone(), history);

        let config = term::Config { scrolling_history: scrollback, kitty_keyboard: true, ..Default::default() };
        let term = Arc::new(FairMutex::new(Term::new(config, &size, listener.clone())));

        let event_loop = EventLoop::new(term.clone(), listener, pty, options.drain_on_exit, false)?;
        let notifier = Notifier(event_loop.channel());
        event_loop.spawn();

        Ok(Self {
            id,
            term,
            profile: profile.clone(),
            title: None,
            signals,
            pid,
            exited: false,
            woken,
            notifier,
            size,
            widened: None,
        })
    }

    /// Call on [`Event::Wakeup`], before looking at what's new: output from here on
    /// sends another.
    pub fn woke(&self) {
        self.woken.store(false, Ordering::Release);
    }

    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        self.notifier.notify(bytes);
    }

    pub fn size(&self) -> GridSize {
        self.size
    }

    pub fn resize(&mut self, size: GridSize) {
        if size == self.size || size.cols == 0 || size.lines == 0 {
            return;
        }
        if size.cols != self.size.cols {
            self.widened = Some((Instant::now(), RowCopier::default()));
        }
        self.size = size;
        self.term.lock().resize(size);
        self.notifier.on_resize(size.window_size());
    }

    /// Copy a slice of the rows after a change of width, once it has settled. False if
    /// there was nothing to copy, or not yet.
    fn copy_rows(&mut self, now: Instant) -> bool {
        let Some((changed, copier)) = self.widened.as_mut() else { return false };
        if now.saturating_duration_since(*changed) < SETTLED {
            return false;
        }
        match copier.slice(&mut self.term.lock(), SLICE) {
            Slice::Waiting => return false,
            Slice::More => {}
            Slice::Done => self.widened = None,
        }
        true
    }

    /// Lines of history and columns, for the log. No lines while a full-screen program
    /// runs, as the history is out of reach then.
    pub fn history_size(&self) -> (Option<usize>, usize) {
        let term = self.term.lock();
        let full_screen = term.mode().contains(TermMode::ALT_SCREEN);
        ((!full_screen).then(|| term.history_size()), self.size.cols)
    }

    pub fn scroll(&self, scroll: Scroll) {
        self.term.lock().scroll_display(scroll);
    }

    /// The program's title, or the profile name when there's none or it's just the
    /// shell's executable path (which ConPTY reports by default).
    pub fn display_title(&self) -> &str {
        self.title
            .as_deref()
            .filter(|t| !t.is_empty() && !is_exe_path(t))
            .unwrap_or(&self.profile.name)
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        let _ = self.notifier.0.send(Msg::Shutdown);
    }
}

/// Call once at startup, before spawning panes.
pub fn setup_env() {
    tty::setup_env();
}

fn is_exe_path(title: &str) -> bool {
    let t = title.trim().to_ascii_lowercase();
    t.ends_with(".exe") && (t.contains('\\') || t.contains('/'))
}

#[cfg(test)]
mod tests {
    #[test]
    fn exe_path_titles() {
        assert!(super::is_exe_path(r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe"));
        assert!(!super::is_exe_path("vim README.md"));
    }

    /// A real shell on a real PTY: output reaches the grid through the OSC scanner,
    /// prompt marks land on the prompt's cells, and exit codes are recorded.
    #[cfg(unix)]
    #[test]
    fn shell_output_and_prompt_marks_reach_the_grid() {
        use super::*;
        use alacritty_terminal::index::{Column, Line, Point};
        use std::time::{Duration, Instant};

        let profile = Profile {
            name: "sh".into(),
            command: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                r"printf '\033]133;A\007$ \033]133;B\007'; echo hello; printf '\033]133;D;3\007\033]133;A\007$ '; sleep 5".into(),
            ],
            ..Default::default()
        };
        let size = GridSize { cols: 40, lines: 10, cell_width: 8, cell_height: 16 };
        let pane = Pane::spawn(1, &profile, size, 100, false, Arc::new(|_, _| {})).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let done = {
                let term = pane.term.lock();
                let row = |l: i32| (0..10).map(|c| term.grid()[Point::new(Line(l), Column(c))].c).collect::<String>();
                (row(0).starts_with("$ hello") && row(1).starts_with("$ "), format!("{:?} / {:?}", row(0), row(1)))
            };
            if done.0 {
                break;
            }
            assert!(Instant::now() < deadline, "shell output never arrived: {}", done.1);
            std::thread::sleep(Duration::from_millis(20));
        }
        let term = pane.term.lock();
        let uri = |l: i32, c: usize| term.grid()[Point::new(Line(l), Column(c))].hyperlink().map(|h| h.uri().to_string());
        assert_eq!(uri(0, 0).as_deref(), Some("nterm:prompt/1"));
        assert_eq!(uri(0, 2), None, "the mark ends with the prompt");
        assert_eq!(uri(1, 0).as_deref(), Some("nterm:prompt/2"));
        let signals = pane.signals.lock();
        assert_eq!((signals.prompts, signals.exit_code(1)), (2, Some(3)));
    }

    #[test]
    fn one_wake_up_until_it_is_seen() {
        use super::*;
        let got = Arc::new(Mutex::new(Vec::new()));
        let (seen, woken) = (got.clone(), Arc::new(AtomicBool::new(false)));
        let l = Listener { id: 7, sink: Arc::new(move |id, e| seen.lock().push((id, format!("{e:?}")))), woken: woken.clone() };
        for _ in 0..3 {
            l.clone().send_event(Event::Wakeup);
        }
        // Everything else gets through, each time.
        l.send_event(Event::Bell);
        l.send_event(Event::Bell);
        assert_eq!(std::mem::take(&mut *got.lock()), [(7, "Wakeup".into()), (7, "Bell".into()), (7, "Bell".into())]);
        woken.store(false, Ordering::Release);
        l.send_event(Event::Wakeup);
        assert_eq!(got.lock().len(), 1);
    }

    /// Output after a wake-up was seen sends the next one.
    #[cfg(unix)]
    #[test]
    fn later_output_wakes_again() {
        use super::*;
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let profile = Profile { name: "sh".into(), command: "/bin/sh".into(), args: vec!["-c".into(), "while read x; do echo $x; done".into()], ..Default::default() };
        let sink: EventSink = Arc::new(move |_, e| if matches!(e, Event::Wakeup) { let _ = tx.lock().send(()); });
        let pane = Pane::spawn(1, &profile, size(40), 100, false, sink).unwrap();
        for i in 0..5 {
            let want = format!("line{i}");
            pane.write(format!("{want}\n").into_bytes());
            loop {
                rx.recv_timeout(std::time::Duration::from_secs(10)).expect("a wake-up for each line");
                pane.woke();
                let term = pane.term.lock();
                let text: String = term.grid().display_iter().map(|c| c.c).collect();
                // Echoed by the terminal and then printed.
                if text.matches(&want).count() == 2 {
                    break;
                }
            }
        }
    }

    /// A pane whose shell ran `script` and is still there.
    #[cfg(unix)]
    fn pane(script: &str, until: impl Fn(&super::Pane) -> bool) -> super::Pane {
        use super::*;
        use std::time::Duration;
        let profile = Profile { name: "sh".into(), command: "/bin/sh".into(), args: vec!["-c".into(), format!("{script}; exec cat")], ..Default::default() };
        let pane = Pane::spawn(1, &profile, size(100), 10_000, false, Arc::new(|_, _| {})).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !until(&pane) {
            assert!(Instant::now() < deadline, "the output never arrived");
            std::thread::sleep(Duration::from_millis(10));
        }
        pane
    }

    #[cfg(unix)]
    fn size(cols: usize) -> super::GridSize {
        super::GridSize { cols, lines: 20, cell_width: 8, cell_height: 16 }
    }

    #[cfg(unix)]
    #[test]
    fn rows_are_copied_once_the_width_has_settled_one_pane_at_a_time() {
        use super::rows::copy_rows;
        use std::time::{Duration, Instant};

        let full = || pane("seq 1 9000", |p| p.history_size().0 >= Some(8981));
        let mut panes = [full(), full()];
        let now = || Instant::now() + Duration::from_millis(1001);
        assert!(!copy_rows(&mut panes, now()), "nothing changed");
        // Another height leaves the rows as they are.
        for p in &mut panes {
            p.resize(super::GridSize { lines: 30, ..size(100) });
        }
        assert!(!copy_rows(&mut panes, now()));

        panes.iter_mut().for_each(|p| p.resize(size(101)));
        assert!(!copy_rows(&mut panes, Instant::now()), "the width may still change");
        assert!(copy_rows(&mut panes, now()));
        // 9,000 lines are two slices; the second pane waits for the first.
        assert!(panes.iter().all(|p| p.widened.is_some()));
        assert!(copy_rows(&mut panes, now()));
        assert_eq!(panes.each_ref().map(|p| p.widened.is_some()), [false, true]);
        // Another change meanwhile: wait again, and start over.
        assert!(copy_rows(&mut panes, now()));
        panes[1].resize(size(102));
        assert!(!copy_rows(&mut panes, Instant::now()));
        assert!(copy_rows(&mut panes, now()));
        assert!(panes[1].widened.is_some());
        assert!(copy_rows(&mut panes, now()));
        // All done: no more work, ever.
        assert!(panes.iter().all(|p| p.widened.is_none()));
        assert!(!copy_rows(&mut panes, now()));
        assert_eq!(panes[1].history_size(), (Some(8981), 102));
    }

    /// The history of a pane that runs a full-screen program is out of reach, and other
    /// panes don't wait for it.
    #[cfg(unix)]
    #[test]
    fn a_full_screen_program_holds_up_only_its_own_pane() {
        use super::rows::copy_rows;
        use std::time::{Duration, Instant};

        let vim = pane(r"seq 1 100; printf '\033[?1049h'; read x; printf '\033[?1049l'", |p| p.history_size().0.is_none());
        let shell = pane("seq 1 100", |p| p.history_size().0 >= Some(81));
        let mut panes = [vim, shell];
        panes.iter_mut().for_each(|p| p.resize(size(120)));
        let now = || Instant::now() + Duration::from_secs(2);
        assert_eq!(panes[0].history_size(), (None, 120));
        assert!(copy_rows(&mut panes, now()), "the shell's");
        assert_eq!(panes.each_ref().map(|p| p.widened.is_some()), [true, false]);
        assert!(!copy_rows(&mut panes, now()));
        // It ends.
        panes[0].write(&b"\n"[..]);
        let deadline = Instant::now() + Duration::from_secs(20);
        while panes[0].history_size().0.is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(copy_rows(&mut panes, now()));
        assert!(panes[0].widened.is_none());
    }
}
