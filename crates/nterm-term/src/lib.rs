//! Terminal panes: a shell on a PTY (ConPTY on Windows) feeding an alacritty_terminal grid.

pub mod history;
pub mod osc;
mod tee;

use std::borrow::Cow;
use std::sync::Arc;

use alacritty_terminal::event::{Event, EventListener, Notify, OnResize, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, Msg, Notifier};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{self, Term};
use alacritty_terminal::tty;
use anyhow::{Context, Result};
use nterm_config::Profile;
use parking_lot::Mutex;

pub use alacritty_terminal;
pub use osc::{PROMPT_URI, Progress, Signals};

pub type PaneId = u64;

/// Where pane events go; the app turns them into window events.
pub type EventSink = Arc<dyn Fn(PaneId, Event) + Send + Sync>;

#[derive(Clone)]
pub struct Listener {
    id: PaneId,
    sink: EventSink,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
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
    notifier: Notifier,
    size: GridSize,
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

        let listener = Listener { id, sink };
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
            notifier,
            size,
        })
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
        self.size = size;
        self.term.lock().resize(size);
        self.notifier.on_resize(size.window_size());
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
}
