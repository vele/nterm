//! The window, its tabs, and routing of input and terminal events.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use alacritty_terminal::event::Event as TermEvent;
use alacritty_terminal::grid::Scroll;
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::Rgb;
use nterm_config::{Config, Profile, ProfileKind};
use nterm_render::{AgentsView, CLAUDE_COLOR, CommandsView, CursorView, Hit, INTRO_SECONDS, MenuView, Renderer, Rgba, Segment, StatusView, TabView, Ui};
use nterm_git::{CheckState, GitWatcher, RepoStatus};
use nterm_sysmon::{Monitor, human_bytes};
use nterm_term::{GridSize, Pane, PaneId, Progress};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, Ime, KeyEvent, MouseButton, MouseScrollDelta, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Fullscreen, ResizeDirection, UserAttentionType, Window, WindowId};

use crate::input::{self, MouseButton as TermButton};
use crate::commands::{Action, Command};
use crate::links::Link;
use crate::search::SearchState;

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
                "--uninstall-claude-hooks" => launch.claude_hooks = Some(true),
                "-h" | "--help" => return Err(USAGE.into()),
                "-V" | "--version" => return Err(format!("nterm {}", env!("CARGO_PKG_VERSION"))),
                other => return Err(format!("unknown argument: {other}\n\n{USAGE}")),
            }
        }
        Ok(launch)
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
";

pub enum UserEvent {
    Term(PaneId, TermEvent),
    Sysmon,
    Git,
    HistoryResults(u64, Vec<nterm_term::history::HistoryHit>),
    ConfigTick,
    Toast(String),
}

struct Tab {
    pane: Pane,
    /// Output arrived while in the background.
    activity: bool,
    exit_code: Option<i32>,
    /// The cwd last handed to the git watcher.
    git_cwd: Option<String>,
    /// Claude Code running in this pane, from its hook events.
    claude: Option<nterm_claude::ClaudeSession>,
}

struct Menu {
    selected: usize,
}

#[derive(Default)]
struct PaletteState {
    query: String,
    selected: usize,
}

struct WindowState {
    window: Arc<Window>,
    renderer: Renderer,
    tabs: Vec<Tab>,
    active: usize,
    modifiers: ModifiersState,
    mouse: PhysicalPosition<f64>,
    selecting: bool,
    /// For double/triple-click detection.
    last_click: Option<(Instant, Point, u8)>,
    hover: Option<Hit>,
    cursor_icon: CursorIcon,
    last_title_click: Option<Instant>,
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
    last_frame: Instant,
    /// Blinking restarts from here (on key presses) and stops a while after.
    blink_epoch: Instant,
    /// Something is animating; redraw again after this long.
    next_frame: Option<Duration>,
    focused: bool,
    clipboard: Option<arboard::Clipboard>,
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
    next_pane: PaneId,
    start: Instant,
}

impl App {
    pub fn new(proxy: EventLoopProxy<UserEvent>, launch: Launch) -> Self {
        let config = Config::load().unwrap_or_else(|e| {
            log::error!("config error, using defaults: {e:#}");
            Config::default()
        });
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
            next_pane: 1,
            start: Instant::now(),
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

    fn open_profile(&mut self, profile: Profile) {
        let Some(state) = self.state.as_mut() else { return };
        let id = self.next_pane;
        self.next_pane += 1;
        let proxy = self.proxy.clone();
        let sink = Arc::new(move |id, ev| {
            let _ = proxy.send_event(UserEvent::Term(id, ev));
        });
        match Pane::spawn(id, &profile, Self::grid_size(state), self.config.scrollback, self.config.history.enabled, sink) {
            Ok(pane) => {
                state.tabs.push(Tab { pane, activity: false, exit_code: None, git_cwd: None, claude: None });
                state.active = state.tabs.len() - 1;
                self.after_tabs_changed();
            }
            Err(e) => log::error!("could not start {}: {e:#}", profile.name),
        }
    }

    fn close_tab(&mut self, event_loop: &ActiveEventLoop, index: usize) {
        let Some(state) = self.state.as_mut() else { return };
        if index >= state.tabs.len() {
            return;
        }
        let removed = state.tabs.remove(index);
        self.git.remove(removed.pane.id);
        if state.tabs.is_empty() {
            event_loop.exit();
            return;
        }
        if state.active >= index && state.active > 0 {
            state.active -= 1;
        }
        self.after_tabs_changed();
    }

    fn select_tab(&mut self, index: usize) {
        let Some(state) = self.state.as_mut() else { return };
        if index < state.tabs.len() {
            state.active = index;
            self.after_tabs_changed();
        }
    }

    fn after_tabs_changed(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let focused = state.focused;
        for (i, tab) in state.tabs.iter_mut().enumerate() {
            tab.pane.term.lock().is_focused = focused && i == state.active;
        }
        state.cursor_anim = None;
        if let Some(tab) = state.tabs.get_mut(state.active) {
            tab.activity = false;
            state.window.set_title(&format!("{} — nterm", tab.pane.display_title()));
        }
        self.monitor.watch(state.tabs.iter().filter_map(|t| t.pane.pid).collect());
        state.window.request_redraw();
    }

    /// Re-fit every pane to the current layout (after resize, DPI or font changes).
    fn relayout(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let size = Self::grid_size(state);
        for tab in &mut state.tabs {
            tab.pane.resize(size);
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
                self.relayout();
            }
            Err(e) => log::error!("config error, keeping the previous one: {e:#}"),
        }
    }

    fn handle_term_event(&mut self, event_loop: &ActiveEventLoop, id: PaneId, event: TermEvent) {
        let Some(state) = self.state.as_mut() else { return };
        let Some(index) = state.tabs.iter().position(|t| t.pane.id == id) else { return };
        let is_active = index == state.active;
        let tab = &mut state.tabs[index];
        match event {
            TermEvent::Wakeup => {
                if !tab.pane.signals.lock().claude.is_empty() {
                    state.window.request_redraw();
                }
                if is_active {
                    state.window.request_redraw();
                } else if !tab.activity {
                    tab.activity = true;
                    state.window.request_redraw();
                }
            }
            TermEvent::Title(title) => {
                tab.pane.title = Some(title);
                if is_active {
                    state.window.set_title(&format!("{} — nterm", tab.pane.display_title()));
                }
                state.window.request_redraw();
            }
            TermEvent::ResetTitle => {
                tab.pane.title = None;
                state.window.request_redraw();
            }
            TermEvent::PtyWrite(text) => tab.pane.write(text.into_bytes()),
            TermEvent::ClipboardStore(_, text) => {
                if let Some(cb) = state.clipboard.as_mut() {
                    let _ = cb.set_text(text);
                }
            }
            TermEvent::ClipboardLoad(_, format) => {
                let text = state.clipboard.as_mut().and_then(|cb| cb.get_text().ok()).unwrap_or_default();
                tab.pane.write(format(&text).into_bytes());
            }
            TermEvent::ColorRequest(index, format) => {
                let palette = state.renderer.palette();
                let color = tab.pane.term.lock().colors()[index].unwrap_or_else(|| {
                    let c = match index {
                        256 => palette.foreground,
                        257 => palette.background,
                        258 => palette.cursor,
                        i => palette.colors[i.min(255)],
                    };
                    Rgb { r: (c[0] * 255.0) as u8, g: (c[1] * 255.0) as u8, b: (c[2] * 255.0) as u8 }
                });
                tab.pane.write(format(color).into_bytes());
            }
            TermEvent::TextAreaSizeRequest(format) => {
                let size = tab.pane.size();
                tab.pane.write(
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
                if !state.focused || !is_active {
                    state.window.request_user_attention(Some(UserAttentionType::Informational));
                }
            }
            TermEvent::ChildExit(status) => {
                tab.exit_code = status.code();
            }
            TermEvent::Exit => {
                // Close quietly on success; keep a failed shell open so its output can be read.
                match tab.exit_code {
                    Some(code) if code != 0 => {
                        tab.pane.exited = true;
                        state.window.request_redraw();
                    }
                    _ => self.close_tab(event_loop, index),
                }
            }
            TermEvent::MouseCursorDirty | TermEvent::CursorBlinkingChange => {}
        }
    }

    // --- Input ---

    fn paste(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let Some(text) = state.clipboard.as_mut().and_then(|cb| cb.get_text().ok()) else { return };
        if let Some(tab) = state.tabs.get(state.active) {
            let mode = *tab.pane.term.lock().mode();
            tab.pane.scroll(Scroll::Bottom);
            tab.pane.write(input::paste_bytes(&text, mode));
        }
    }

    /// Copy the selection; returns false if there was nothing selected.
    fn copy(&mut self) -> bool {
        let Some(state) = self.state.as_mut() else { return false };
        let Some(tab) = state.tabs.get(state.active) else { return false };
        let text = {
            let mut term = tab.pane.term.lock();
            let text = term.selection_to_string();
            term.selection = None;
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
                tab.pane.scroll(Scroll::Bottom);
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
            Key::Named(NamedKey::Enter) => search.step(&mut tab.pane.term.lock(), !mods.shift_key()),
            Key::Named(NamedKey::ArrowUp) if search.history_mode => search.move_selection(-1),
            Key::Named(NamedKey::ArrowDown) if search.history_mode => search.move_selection(1),
            Key::Named(NamedKey::PageUp) if search.history_mode => search.move_selection(-10),
            Key::Named(NamedKey::PageDown) if search.history_mode => search.move_selection(10),
            Key::Named(NamedKey::ArrowUp) => search.step(&mut tab.pane.term.lock(), true),
            Key::Named(NamedKey::ArrowDown) => search.step(&mut tab.pane.term.lock(), false),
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
            search.update(&mut tab.pane.term.lock(), &self.proxy);
        }
        state.window.request_redraw();
    }

    fn command_list(&self) -> Vec<Command> {
        let mut out = Vec::new();
        let Some(state) = self.state.as_ref() else { return out };
        for (i, p) in self.profiles.iter().enumerate() {
            let hint = if i == self.config.default_profile_index(&self.profiles) { "Ctrl+Shift+T" } else { "" };
            out.push(Command { dot: Some(profile_color(p)), ..Command::new(format!("New tab: {}", p.name), hint, Action::NewTab(i)) });
        }
        for (i, t) in state.tabs.iter().enumerate().filter(|&(i, _)| i != state.active) {
            let hint = if i < 9 { format!("Ctrl+Alt+{}", i + 1) } else { String::new() };
            let claude = t.claude.as_ref().map(|c| format!("  ✳ {}", c.status.label())).unwrap_or_default();
            out.push(Command {
                dot: Some(profile_color(&t.pane.profile)),
                ..Command::new(format!("Go to tab {}: {}{claude}", i + 1, t.pane.display_title()), hint, Action::GoToTab(i))
            });
        }
        out.extend(crate::commands::actions());
        out
    }

    fn handle_palette_key(&mut self, event_loop: &ActiveEventLoop, event: &KeyEvent) {
        let commands = self.command_list();
        let Some(state) = self.state.as_mut() else { return };
        let mods = state.modifiers;
        let Some(palette) = state.commands.as_mut() else { return };
        let n = crate::commands::filter(&commands, &palette.query).len();
        match &event.logical_key {
            Key::Named(NamedKey::Escape) => state.commands = None,
            Key::Named(NamedKey::ArrowDown) if n > 0 => palette.selected = (palette.selected + 1) % n,
            Key::Named(NamedKey::ArrowUp) if n > 0 => palette.selected = (palette.selected + n - 1) % n,
            Key::Named(NamedKey::PageDown) if n > 0 => palette.selected = (palette.selected + 8).min(n - 1),
            Key::Named(NamedKey::PageUp) => palette.selected = palette.selected.saturating_sub(8),
            Key::Named(NamedKey::Enter) => {
                let hits = crate::commands::filter(&commands, &palette.query);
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
            Action::Agents => state.agents = Some(0),
            Action::OpenGitHub => {
                let repo = state.tabs.get(state.active).and_then(|t| self.git.get(t.pane.id));
                match repo.as_ref().and_then(repo_url) {
                    Some(url) => open_url(&url),
                    None => self.toast("This tab isn't in a GitHub repo"),
                }
            }
            Action::Copy => {
                if self.copy() {
                    self.toast("Copied");
                }
            }
            Action::Paste => self.paste(),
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
                    let mut term = tab.pane.term.lock();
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
                        "Claude hooks: something failed, see nterm.log"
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
        }
        if let Some(s) = self.state.as_ref() {
            s.window.request_redraw();
        }
    }

    fn handle_key(&mut self, event_loop: &ActiveEventLoop, event: KeyEvent) {
        if event.state != ElementState::Pressed {
            return;
        }
        let Some(state) = self.state.as_mut() else { return };
        let mods = state.modifiers;
        let ctrl = mods.control_key();
        let shift = mods.shift_key();
        let alt = mods.alt_key();
        state.blink_epoch = Instant::now();

        // Any key skips the intro.
        if state.intro.take().is_some() {
            state.window.request_redraw();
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
            let n = state.tabs.iter().filter(|t| t.claude.is_some()).count();
            match &event.logical_key {
                Key::Named(NamedKey::Escape) => state.agents = None,
                Key::Named(NamedKey::ArrowDown) if n > 0 => state.agents = Some((selected + 1) % n),
                Key::Named(NamedKey::ArrowUp) if n > 0 => state.agents = Some((selected + n - 1) % n),
                Key::Named(NamedKey::Enter) => {
                    state.agents = None;
                    let target = state.tabs.iter().enumerate().filter(|(_, t)| t.claude.is_some()).nth(selected).map(|(i, _)| i);
                    if let Some(i) = target {
                        self.select_tab(i);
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
            state.agents = Some(0);
            state.window.request_redraw();
            return;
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
                    let i = state.active;
                    self.close_tab(event_loop, i);
                    return;
                }
                (Some('c'), _) => {
                    self.copy();
                    return;
                }
                (Some('g'), _) => {
                    let repo = state.tabs.get(state.active).and_then(|t| self.git.get(t.pane.id));
                    if let Some(url) = repo.as_ref().and_then(repo_url) {
                        open_url(&url);
                    }
                    return;
                }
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
                _ => {}
            }
        }
        if ctrl && alt && !shift
            && let Some(d) = key_char.and_then(|c| c.to_digit(10))
                && d >= 1 {
                    self.select_tab(d as usize - 1);
                    return;
                }
        let Some(state) = self.state.as_mut() else { return };
        if shift && !ctrl {
            match &event.logical_key {
                Key::Named(NamedKey::PageUp) => {
                    if let Some(t) = state.tabs.get(state.active) {
                        t.pane.scroll(Scroll::PageUp);
                    }
                    state.window.request_redraw();
                    return;
                }
                Key::Named(NamedKey::PageDown) => {
                    if let Some(t) = state.tabs.get(state.active) {
                        t.pane.scroll(Scroll::PageDown);
                    }
                    state.window.request_redraw();
                    return;
                }
                Key::Named(NamedKey::Insert) => {
                    self.paste();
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

        let Some(tab) = state.tabs.get(state.active) else { return };
        if tab.pane.exited {
            // Any key closes a tab whose shell has exited.
            let i = state.active;
            self.close_tab(event_loop, i);
            return;
        }
        let mode = *tab.pane.term.lock().mode();
        if let Some(bytes) = input::encode_key(&event.logical_key, key_char, event.text.as_deref(), mods, mode) {
            {
                let mut term = tab.pane.term.lock();
                term.selection = None;
                term.scroll_display(Scroll::Bottom);
            }
            tab.pane.write(bytes);
        }
    }

    fn grid_point(state: &WindowState) -> (Point, Side, usize, usize) {
        let layout = state.renderer.layout();
        let (col, line, right) = layout.cell_at(state.mouse.x as f32, state.mouse.y as f32);
        let offset = state.tabs.get(state.active).map_or(0, |t| t.pane.term.lock().grid().display_offset());
        let point = Point::new(Line(line as i32 - offset as i32), Column(col));
        (point, if right { Side::Right } else { Side::Left }, col, line)
    }

    fn mouse_mode(state: &WindowState) -> Option<TermMode> {
        let tab = state.tabs.get(state.active)?;
        let mode = *tab.pane.term.lock().mode();
        // Shift forces local selection, like xterm.
        (mode.intersects(TermMode::MOUSE_MODE) && !state.modifiers.shift_key()).then_some(mode)
    }

    fn handle_mouse_button(&mut self, event_loop: &ActiveEventLoop, button: MouseButton, pressed: bool) {
        let Some(state) = self.state.as_mut() else { return };
        let layout = state.renderer.layout();
        let (x, y) = (state.mouse.x as f32, state.mouse.y as f32);

        if pressed && state.intro.take().is_some() {
            state.window.request_redraw();
            return;
        }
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
                let _ = state.window.drag_resize_window(dir);
                return;
            }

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
                (Hit::ProfileMenu, _) | (Hit::NewTab, MouseButton::Right) => {
                    state.menu = Some(Menu { selected: self.config.default_profile_index(&self.profiles) });
                    state.window.request_redraw();
                }
                (Hit::TabClose(i), MouseButton::Left) | (Hit::Tab(i) | Hit::TabClose(i), MouseButton::Middle) => {
                    self.close_tab(event_loop, i)
                }
                (Hit::Tab(i), MouseButton::Left) => self.select_tab(i),
                (Hit::Minimize, MouseButton::Left) => state.window.set_minimized(true),
                (Hit::Maximize, MouseButton::Left) => state.window.set_maximized(!state.window.is_maximized()),
                (Hit::Close, MouseButton::Left) => event_loop.exit(),
                (Hit::TitleBar, MouseButton::Left) => {
                    let now = Instant::now();
                    let double = state.last_title_click.is_some_and(|t| now - t < Duration::from_millis(400));
                    state.last_title_click = Some(now);
                    if double {
                        state.window.set_maximized(!state.window.is_maximized());
                    } else {
                        let _ = state.window.drag_window();
                    }
                }
                _ => {}
            }
            return;
        }

        // Ctrl+click opens links, even in apps that take the mouse.
        if pressed && button == MouseButton::Left && state.modifiers.control_key()
            && let Some(link) = state.link.clone() {
                open_url(&link.url);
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
                    tab.pane.write(bytes);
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
                    tab.pane.term.lock().selection = Some(Selection::new(ty, point, side));
                }
                state.selecting = true;
                state.window.request_redraw();
            }
            (MouseButton::Left, false) => state.selecting = false,
            // Right click: copy if there's a selection, else paste (Windows console behavior).
            (MouseButton::Right, true) => {
                if !self.copy() {
                    self.paste();
                }
            }
            (MouseButton::Middle, true) => self.paste(),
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
        Self::update_link(state);
        let resize = if state.selecting { None } else { resize_direction(&state.window, x, y, layout.scale) };
        let icon = match resize {
            Some(dir) => CursorIcon::from(dir),
            None if state.link.is_some() => CursorIcon::Pointer,
            None if matches!(layout.hit(x, y, state.tabs.len()), Hit::Grid) => CursorIcon::Text,
            None => CursorIcon::Default,
        };
        if icon != state.cursor_icon {
            state.cursor_icon = icon;
            state.window.set_cursor(icon);
        }

        if state.selecting {
            let (point, side, _, _) = Self::grid_point(state);
            if let Some(tab) = state.tabs.get(state.active) {
                let mut term = tab.pane.term.lock();
                if let Some(sel) = term.selection.as_mut() {
                    sel.update(point, side);
                }
                // Dragging past the edges scrolls.
                if y < layout.grid.y {
                    term.scroll_display(Scroll::Delta(1));
                } else if y > layout.grid.y + layout.grid.h {
                    term.scroll_display(Scroll::Delta(-1));
                }
            }
            state.window.request_redraw();
        }
    }

    /// Find the link under the mouse while Ctrl is held.
    fn update_link(state: &mut WindowState) {
        let layout = state.renderer.layout();
        let (x, y) = (state.mouse.x as f32, state.mouse.y as f32);
        let over_grid = layout.grid.contains(x, y);
        let link = if state.modifiers.control_key() && over_grid && !state.selecting {
            let (point, ..) = Self::grid_point(state);
            state.tabs.get(state.active).and_then(|t| crate::links::link_at(&t.pane.term.lock(), point))
        } else {
            None
        };
        if link != state.link {
            state.link = link;
            let icon = if state.link.is_some() { CursorIcon::Pointer } else if over_grid { CursorIcon::Text } else { CursorIcon::Default };
            if icon != state.cursor_icon {
                state.cursor_icon = icon;
                state.window.set_cursor(icon);
            }
            state.window.request_redraw();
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
        let mouse_mode = Self::mouse_mode(state);
        let (_, _, col, line) = Self::grid_point(state);
        let Some(tab) = state.tabs.get(state.active) else { return };
        let mode = *tab.pane.term.lock().mode();
        if let Some(mode) = mouse_mode {
            let b = if lines > 0 { TermButton::WheelUp } else { TermButton::WheelDown };
            for _ in 0..lines.unsigned_abs() {
                if let Some(bytes) = input::mouse_report(b, true, false, col, line, state.modifiers, mode) {
                    tab.pane.write(bytes);
                }
            }
        } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            // Full-screen apps without mouse support get arrow keys.
            let seq: &[u8] = if lines > 0 { b"\x1bOA" } else { b"\x1bOB" };
            tab.pane.write(seq.repeat(lines.unsigned_abs() as usize));
        } else {
            tab.pane.scroll(Scroll::Delta(lines));
            state.window.request_redraw();
        }
    }

    // --- Drawing ---

    fn status_view(&self, state: &WindowState) -> StatusView {
        let mut status = StatusView::default();
        let snap = self.monitor.snapshot();
        let Some(tab) = state.tabs.get(state.active) else { return status };
        let pane = &tab.pane;

        status.dot = Some(profile_color(&pane.profile));
        if let Some(session) = tab.claude.as_ref().filter(|s| crate::claude::mark(s).is_some()) {
            let color = if session.status == nterm_claude::Status::WaitingForInput {
                state.renderer.palette().colors[3]
            } else {
                CLAUDE_COLOR
            };
            status.badge = Some((crate::claude::status_badge(session), color));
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
        if let Some(code) = tab.exit_code.filter(|_| pane.exited) {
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
        if let Some(t) = tree {
            status.right.push(Segment::Text { text: format!("{} {} · {}", t.processes, if t.processes == 1 { "proc" } else { "procs" }, human_bytes(t.mem)), warn: false });
        }
        if snap.mem_total > 0 {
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
            status.right.push(Segment::Text { text: format!("WSL {}", human_bytes(wsl)), warn: false });
        }
        let size = pane.size();
        status.right.push(Segment::Text { text: format!("{}×{}", size.cols, size.lines), warn: false });
        status
    }

    /// Apply Claude Code hook events from every pane; flash the taskbar when a background
    /// session finishes or needs input.
    fn sync_claude(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        let now = SystemTime::now();
        let mut attention = false;
        for (i, tab) in state.tabs.iter_mut().enumerate() {
            let payloads = std::mem::take(&mut tab.pane.signals.lock().claude);
            let t = crate::claude::apply_payloads(&mut tab.claude, payloads, now);
            crate::claude::expire(&mut tab.claude, now);
            let watching = state.focused && i == state.active;
            if (t.finished || t.needs_input) && !watching {
                tab.activity = i != state.active;
                attention = true;
            }
        }
        if attention {
            state.window.request_user_attention(Some(UserAttentionType::Informational));
        }
    }

    /// Point the git watcher at each pane's current directory.
    fn sync_git(&mut self) {
        let Some(state) = self.state.as_mut() else { return };
        for tab in &mut state.tabs {
            let cwd = tab.pane.signals.lock().cwd.clone();
            if cwd.is_some() && cwd != tab.git_cwd {
                tab.git_cwd = cwd.clone();
                self.git.set_target(tab.pane.id, cwd.unwrap_or_default(), wsl_distro(&tab.pane.profile));
            }
        }
    }

    fn render(&mut self) {
        self.sync_git();
        self.sync_claude();
        let status = match self.state.as_ref() {
            Some(state) => self.status_view(state),
            None => return,
        };
        let time = self.start.elapsed().as_secs_f32();
        let commands_list = if self.state.as_ref().is_some_and(|s| s.commands.is_some()) { self.command_list() } else { Vec::new() };
        let Some(state) = self.state.as_mut() else { return };

        let signals: Vec<_> = state.tabs.iter().map(|t| t.pane.signals.lock().progress).collect();
        let tabs: Vec<TabView> = state
            .tabs
            .iter()
            .zip(&signals)
            .map(|(t, p)| TabView {
                title: t.pane.display_title(),
                dot: profile_color(&t.pane.profile),
                claude: t.claude.as_ref().and_then(crate::claude::mark),
                progress: *p,
                exited: t.pane.exited,
                activity: t.activity,
            })
            .collect();
        let menu = state.menu.as_ref().map(|m| MenuView {
            title: "New tab",
            items: self.profiles.iter().map(|p| (p.name.clone(), profile_color(p))).collect(),
            selected: m.selected,
        });

        let now = SystemTime::now();
        let agent_tabs: Vec<usize> = state.tabs.iter().enumerate().filter(|(_, t)| t.claude.is_some()).map(|(i, _)| i).collect();
        let agents = state.agents.map(|selected| AgentsView {
            sessions: agent_tabs
                .iter()
                .filter_map(|&i| {
                    let t = &state.tabs[i];
                    crate::claude::agent_view(t.pane.display_title(), t.claude.as_ref()?, now)
                })
                .collect(),
            selected,
        });
        let claude_working = state.tabs.iter().any(|t| t.claude.as_ref().is_some_and(|c| c.status == nterm_claude::Status::Working));

        let frame_now = Instant::now();
        let dt = (frame_now - state.last_frame).as_secs_f32().min(0.1);
        state.last_frame = frame_now;
        let intro = state.intro.map(|t| t.elapsed().as_secs_f32()).filter(|&t| t < INTRO_SECONDS);
        if intro.is_none() {
            state.intro = None;
        }
        let toast = state.toast.as_ref().map(|(m, t)| (m.clone(), t.elapsed().as_secs_f32())).filter(|(_, t)| *t < 2.2);
        let toast_view = toast.as_ref().map(|(m, t)| (m.as_str(), (t / 0.15).min(1.0).min((2.2 - t) / 0.4)));

        let palette_items = state.commands.as_ref().map(|p| (p.query.clone(), p.selected));
        let term_guard = state.tabs.get(state.active).map(|t| t.pane.term.lock());

        // Cursor: glide toward the real position, blink while typing.
        let mut gliding = false;
        let cursor_target = term_guard.as_deref().map(|t| {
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

        let commands = palette_items.as_ref().map(|(query, selected)| {
            let items: Vec<_> = crate::commands::filter(&commands_list, query).into_iter().map(|(_, item)| item).collect();
            let selected = (*selected).min(items.len().saturating_sub(1));
            CommandsView { query, items, selected }
        });
        let search = state.search.as_mut().map(|s| s.view(term_guard.as_deref()));
        let ui = Ui {
            tabs,
            active: state.active,
            hover: state.hover,
            maximized: state.window.is_maximized(),
            focused: state.focused,
            term: term_guard.as_deref(),
            cursor: CursorView { visible: true, alpha: cursor_alpha, glide },
            link: state.link.as_ref().map(|l| (l.start, l.end)),
            commands,
            intro,
            toast: toast_view,
            status,
            menu,
            search,
            agents,
            time,
        };
        if let Err(e) = state.renderer.render(&ui) {
            log::error!("render: {e:#}");
        }
        drop(ui);
        drop(term_guard);

        // Animations redraw on a timer rather than every vsync: smooth ones at ~60 fps,
        // the rest (caret, spinners, pulsing Claude marks, blinking) slower.
        state.next_frame = if intro.is_some() || gliding || toast.is_some() {
            Some(Duration::from_millis(16))
        } else if blinking || state.search.is_some() || state.commands.is_some() {
            Some(Duration::from_millis(33))
        } else if claude_working || signals.iter().any(|p| matches!(p, Some(Progress::Indeterminate))) {
            Some(Duration::from_millis(40))
        } else {
            None
        };
    }
}

/// The WSL distro a profile runs in (`wsl.exe -d <name>`).
pub fn wsl_distro(p: &Profile) -> Option<String> {
    if p.kind != ProfileKind::Wsl {
        return None;
    }
    p.args.iter().position(|a| a == "-d" || a == "--distribution").and_then(|i| p.args.get(i + 1)).cloned()
}

/// Status bar pieces for a repo: branch, then PR and CI state in their colors.
fn git_badges(repo: &RepoStatus, palette: &nterm_render::Palette) -> Vec<(String, Rgba)> {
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
        let attrs = Window::default_attributes()
            .with_title("nterm")
            .with_inner_size(LogicalSize::new(self.config.window.width, self.config.window.height))
            .with_min_inner_size(LogicalSize::new(420, 240))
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
            last_click: None,
            hover: None,
            cursor_icon: CursorIcon::Default,
            last_title_click: None,
            menu: None,
            search: None,
            agents: None,
            commands: None,
            link: None,
            intro: self.config.window.intro.then(Instant::now),
            toast: None,
            cursor_anim: None,
            last_frame: Instant::now(),
            blink_epoch: Instant::now(),
            next_frame: None,
            focused: true,
            clipboard: arboard::Clipboard::new().ok(),
        });
        for profile in self.launch.resolve(&self.config, &self.profiles) {
            self.open_profile(profile);
        }
        if self.state.as_ref().is_some_and(|s| s.tabs.is_empty()) {
            log::error!("no shell could be started");
            event_loop.exit();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Term(id, ev) => self.handle_term_event(event_loop, id, ev),
            UserEvent::Sysmon | UserEvent::Git => {
                if let Some(s) = self.state.as_ref() {
                    s.window.request_redraw();
                }
            }
            UserEvent::ConfigTick => self.reload_config(),
            UserEvent::Toast(msg) => self.toast(msg),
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
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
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
                    state.focused = focused;
                    if focused {
                        state.window.request_user_attention(None);
                    }
                    if let Some(tab) = state.tabs.get(state.active) {
                        let mut term = tab.pane.term.lock();
                        term.is_focused = focused;
                        // Focus reporting (CSI I / CSI O) for apps that ask for it.
                        if term.mode().contains(TermMode::FOCUS_IN_OUT) {
                            tab.pane.write(if focused { &b"\x1b[I"[..] } else { &b"\x1b[O"[..] });
                        }
                    }
                    state.window.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                if let Some(state) = self.state.as_mut() {
                    state.modifiers = mods.state();
                    Self::update_link(state);
                }
            }
            WindowEvent::KeyboardInput { event, .. } => self.handle_key(event_loop, event),
            WindowEvent::Ime(Ime::Commit(text)) => {
                if let Some(state) = self.state.as_ref()
                    && let Some(tab) = state.tabs.get(state.active) {
                        tab.pane.write(text.into_bytes());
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
            WindowEvent::RedrawRequested => self.render(),
            _ => {}
        }
    }

    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        if let StartCause::ResumeTimeReached { .. } = cause
            && let Some(state) = self.state.as_ref() {
                state.window.request_redraw();
            }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        match self.state.as_ref().and_then(|s| s.next_frame) {
            Some(d) => event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + d)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

#[cfg(test)]
mod tests {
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
        let l = Launch { profiles: vec!["ubuntu".into()], exec: Some(vec!["htop".into()]), claude_hooks: None, render_demo: None };
        let p = l.resolve(&Config::default(), &profiles).remove(0);
        assert_eq!(p.command, "wsl.exe");
        assert_eq!(p.args, ["-d", "Ubuntu", "--", "htop"]);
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
    fn shortens_wsl_home() {
        assert_eq!(shorten_path("/home/someone/src/app"), "~/src/app");
        assert_eq!(shorten_path("/etc"), "/etc");
    }
}
