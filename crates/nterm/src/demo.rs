//! `nterm --render-demo DIR`: render scripted scenes offscreen to PNG, for the README
//! and for checking UI changes without opening a window. Nothing here is real data.

use std::path::Path;

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::Config as TermConfig;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
use anyhow::{Context, Result};
use nterm_config::Config;
use nterm_render::{PaneView, 
    AgentSessionView, AgentsView, CLAUDE_COLOR, ClaudeMark, CommandsView, CursorView, HistoryRow, INTRO_SECONDS, Renderer, Rgba,
    SearchView, Segment, StatusView, TabView, Ui,
};
use nterm_term::Progress;

use crate::sidepanel::Tab as SideTab;

const W: u32 = 1440;
const H: u32 = 900;
const SCALE: f32 = 1.25;

fn rgb(hex: u32) -> Rgba {
    [((hex >> 16) & 0xff) as f32 / 255.0, ((hex >> 8) & 0xff) as f32 / 255.0, (hex & 0xff) as f32 / 255.0, 1.0]
}

const WSL: u32 = 0xf08a4b;
const PWSH: u32 = 0x5b9cf5;
const BASH: u32 = 0xf05a5a;

/// The hero session: Claude Code at work in a WSL tab.
const SESSION: &str = "\
\x1b[38;2;143;180;255m~/src/nterm\x1b[0m \x1b[38;2;196;155;245mmain\x1b[0m \x1b[38;2;139;209;124m❯\x1b[0m claude \"add ctrl+click links and a command palette\"

\x1b[38;2;217;119;87m●\x1b[0m I'll split this in two and run both in parallel.

\x1b[38;2;217;119;87m●\x1b[0m \x1b[1mAgent\x1b[0m(Link detection)
  \x1b[2m⎿\x1b[0m  Done \x1b[2m(12 tool uses · 41.2k tokens · 1m 03s)\x1b[0m

\x1b[38;2;217;119;87m●\x1b[0m \x1b[1mAgent\x1b[0m(Command palette)
  \x1b[2m⎿\x1b[0m  Reading crates/nterm/src/app.rs…

\x1b[38;2;217;119;87m●\x1b[0m \x1b[1mUpdate\x1b[0m(crates/nterm/src/links.rs)
  \x1b[2m⎿\x1b[0m  Updated with \x1b[32m118 additions\x1b[0m
     \x1b[2m42\x1b[0m \x1b[48;2;28;48;34m + pub fn link_at<T: EventListener>(term: &Term<T>, point: Point) -> Option<Link> {\x1b[K\x1b[0m
     \x1b[2m43\x1b[0m \x1b[48;2;28;48;34m +     let grid = term.grid();\x1b[K\x1b[0m
     \x1b[2m44\x1b[0m \x1b[48;2;28;48;34m +     // OSC 8 first, then URLs in the text, following wrapped lines.\x1b[K\x1b[0m

\x1b[38;2;217;119;87m●\x1b[0m \x1b[1mBash\x1b[0m(cargo test --workspace)
  \x1b[2m⎿\x1b[0m  test result: \x1b[32mok\x1b[0m. 104 passed; 0 failed
     Opened draft PR: https://github.com/vele/nterm/pull/42

\x1b[38;2;217;119;87m✳\x1b[0m \x1b[38;2;217;119;87mWiring Ctrl+Shift+P into the key handler…\x1b[0m \x1b[2m(esc to interrupt)\x1b[0m

\x1b[2m╭──────────────────────────────────────────────────────────────────────────────────────────────╮\x1b[0m
\x1b[2m│\x1b[0m > \x1b[96G\x1b[2m│\x1b[0m
\x1b[2m╰──────────────────────────────────────────────────────────────────────────────────────────────╯\x1b[0m
  \x1b[2m⏵⏵ accept edits on · 2 agents\x1b[0m  \x1b[38;2;215;186;69m███████▍░░\x1b[0m \x1b[38;2;215;186;69m76%\x1b[0m\x1b[2A\x1b[5G";

fn term_with(text: &str, cols: usize, lines: usize) -> Term<VoidListener> {
    let mut term = Term::new(TermConfig::default(), &TermSize::new(cols, lines), VoidListener);
    let bytes = text.replace('\n', "\r\n");
    Processor::<StdSyncHandler>::new().advance(&mut term, bytes.as_bytes());
    term
}

fn tabs(claude: Option<ClaudeMark>) -> Vec<TabView<'static>> {
    vec![
        TabView { title: "~/src/nterm", claude, dot: rgb(WSL), progress: None, exited: false, activity: false, color: None },
        TabView { title: "cargo build --release", claude: None, dot: rgb(PWSH), progress: Some(Progress::Normal(64)), exited: false, activity: false, color: None },
        TabView { title: "~/src/api", claude: Some(ClaudeMark::NeedsInput), dot: rgb(WSL), progress: None, exited: false, activity: true, color: Some(rgb(0xb083f0)) },
        TabView { title: "Git Bash", claude: None, dot: rgb(BASH), progress: None, exited: false, activity: false, color: None },
    ]
}

fn status(palette_green: Rgba, muted: Rgba) -> StatusView {
    StatusView {
        dot: Some(rgb(WSL)),
        badge: Some(("✳ Opus 5.6 · Edit app.rs · 1 agent · $0.42 · 37% ctx".into(), CLAUDE_COLOR)),
        left: "~/src/nterm".into(),
        progress: None,
        right: vec![
            Segment::Badge { text: "⎇ nterm main".into(), color: muted },
            Segment::Badge { text: "#42 ✓".into(), color: palette_green },
            Segment::Meter { label: "CPU".into(), value: 0.23, text: " 23%".into() },
            Segment::Meter { label: "RAM".into(), value: 0.41, text: "13.1G/32.0G".into() },
            Segment::Text { text: "WSL 3.2G".into(), warn: false },
            Segment::Badge { text: "1 needs you".into(), color: rgb(0xe0af68) },
        ],
        spare: Vec::new(),
        keys: None,
    }
}

struct Scene<'a> {
    term: &'a Term<VoidListener>,
    claude: Option<ClaudeMark>,
    link: Option<(Point, Point)>,
    commands: Option<CommandsView<'a>>,
    search: Option<SearchView<'a>>,
    agents: Option<AgentsView>,
    intro: Option<f32>,
    time: f32,
}

fn ui<'a>(r: &Renderer, scene: Scene<'a>) -> Ui<'a, VoidListener> {
    let p = r.palette();
    let muted = nterm_render::palette::mix(p.chrome, p.foreground, 0.6);
    Ui {
        tabs: tabs(scene.claude),
        active: 0,
        hover: None,
        panes: vec![PaneView { term: scene.term, grid: r.layout().grid, lines: r.layout().lines, focused: true, marks: Vec::new(), hints: Vec::new(), copy_cursor: None, header: None, scrollbar: None, broadcast: false, flash: 0.0, masked: Vec::new() }],
        dividers: Vec::new(),
        cursor: CursorView::default(),
        link: scene.link,
        commands: scene.commands,
        intro: scene.intro,
        toast: None,
        status: status(p.colors[2], muted),
        menu: None,
        search: scene.search,
        agents: scene.agents,
        theme_builder: None,
        side_panel: None,
        tooltip: None,
        context_menu: None,
        maximized: false,
        focused: true,
        time: scene.time,
    }
}

const SPLIT_CLAUDE: &str = "\
\x1b[38;2;143;180;255m~/src/nterm\x1b[0m \x1b[38;2;196;155;245mmain\x1b[0m \x1b[38;2;139;209;124m❯\x1b[0m claude \"add split panes\"

\x1b[38;2;217;119;87m●\x1b[0m Each tab becomes a tree of panes. I'll add the
  layout tree first, then teach the renderer to draw
  several grids.

\x1b[38;2;217;119;87m●\x1b[0m \x1b[1mWrite\x1b[0m(crates/nterm/src/panes.rs)
  \x1b[2m⎿\x1b[0m  Wrote \x1b[32m262 lines\x1b[0m

\x1b[38;2;217;119;87m●\x1b[0m \x1b[1mUpdate\x1b[0m(crates/nterm-render/src/view.rs)
  \x1b[2m⎿\x1b[0m  Updated with \x1b[32m41 additions\x1b[0m and \x1b[31m9 removals\x1b[0m

\x1b[38;2;217;119;87m●\x1b[0m \x1b[1mBash\x1b[0m(cargo test -p nterm panes)
  \x1b[2m⎿\x1b[0m  test result: \x1b[32mok\x1b[0m. 2 passed; 0 failed

\x1b[38;2;217;119;87m✳\x1b[0m \x1b[38;2;217;119;87mWiring Alt+Shift+D…\x1b[0m \x1b[2m(esc to interrupt)\x1b[0m
";

const SPLIT_TESTS: &str = "\
\x1b[38;2;143;180;255m~/src/nterm\x1b[0m \x1b[38;2;139;209;124m❯\x1b[0m cargo watch -x 'test -q'
\x1b[2m[Running 'cargo test -q']\x1b[0m
   \x1b[1;32mCompiling\x1b[0m nterm v0.2.0 (crates/nterm)
    \x1b[1;32mFinished\x1b[0m test profile in 6.41s
running 29 tests
.............................
test result: \x1b[32mok\x1b[0m. 29 passed; 0 failed; finished in 0.02s
\x1b[2m[Finished running. Exit status: 0]\x1b[0m
";

const SPLIT_GIT: &str = "\
\x1b[38;2;143;180;255m~/src/nterm\x1b[0m \x1b[38;2;139;209;124m❯\x1b[0m git log --oneline -5
\x1b[33m5f136a3\x1b[0m Hook script test: tolerate a closed stdin
\x1b[33m996265f\x1b[0m CI: use macos-latest
\x1b[33m5c0f6b3\x1b[0m 0.2.0: icon, smaller font, macOS/Linux builds
\x1b[33m97fbdfc\x1b[0m Claude hooks: keep the user's status line
\x1b[33m7e0fd68\x1b[0m nterm: a GPU terminal for Windows
\x1b[38;2;143;180;255m~/src/nterm\x1b[0m \x1b[38;2;139;209;124m❯\x1b[0m ";

/// A screen that uses the 16 ANSI colors, so themes show their difference.
const THEME_SAMPLE: &str = "\
\x1b[34m~/src/nterm\x1b[0m \x1b[35mmain\x1b[0m \x1b[32m❯\x1b[0m ls
\x1b[1;34massets\x1b[0m  \x1b[1;34mcrates\x1b[0m  \x1b[1;34mdocs\x1b[0m  Cargo.toml  \x1b[1;32minstall.sh\x1b[0m  README.md
\x1b[34m~/src/nterm\x1b[0m \x1b[35mmain\x1b[0m \x1b[32m❯\x1b[0m git diff --stat
 crates/nterm/src/app.rs      | 42 \x1b[32m+++++++++\x1b[31m---\x1b[0m
 crates/nterm/src/session.rs  | 96 \x1b[32m++++++++++++\x1b[0m
\x1b[34m~/src/nterm\x1b[0m \x1b[35mmain\x1b[0m \x1b[32m❯\x1b[0m cargo test -q
\x1b[1;33mwarning\x1b[0m: unused variable: `tab`
\x1b[1;31merror[E0425]\x1b[0m: cannot find value `slot`
test result: \x1b[32mok\x1b[0m. 104 passed; \x1b[36m0 ignored\x1b[0m
\x1b[34m~/src/nterm\x1b[0m \x1b[35mmain\x1b[0m \x1b[32m❯\x1b[0m ";

/// A shell session with things worth copying, for quick select.
const QUICK: &str = "\
\x1b[38;2;143;180;255m~/src/api\x1b[0m \x1b[38;2;139;209;124m❯\x1b[0m git log --oneline -3
\x1b[33m9c1e4b7\x1b[0m Retry webhooks with backoff
\x1b[33m3f2a9d0\x1b[0m Log the request id on 5xx
\x1b[33m77ab0c2\x1b[0m Bump tokio to 1.48
\x1b[38;2;143;180;255m~/src/api\x1b[0m \x1b[38;2;139;209;124m❯\x1b[0m cargo run --release
   \x1b[1;32mCompiling\x1b[0m api v0.9.2
\x1b[1;33mwarning\x1b[0m: unused import: `std::sync::Arc`
  \x1b[34m-->\x1b[0m src/server/routes.rs:14:5
    \x1b[1;32mFinished\x1b[0m release profile in 41.87s
     \x1b[1;32mRunning\x1b[0m target/release/api
listening on 127.0.0.1:8080 (pid 48213)
request 6f1c2a3e-8b4d-4e9a-9c1f-2d7e5b0a4c88 GET /health 200 in 3ms
docs: https://docs.rs/axum/latest/axum/
\x1b[38;2;143;180;255m~/src/api\x1b[0m \x1b[38;2;139;209;124m❯\x1b[0m ";

/// Quick select's labels, and the sticky header, scrollbar and copy mode in a
/// scrolled-back session with shell integration.
fn render_tools(dir: &Path, r: &mut Renderer) -> Result<()> {
    let l = r.layout();
    let p = r.palette().clone();
    let muted = nterm_render::palette::mix(p.chrome, p.foreground, 0.6);
    let base_status = |badge: &str| StatusView {
        dot: Some(rgb(WSL)),
        badge: Some((badge.to_string(), p.colors[3])),
        left: String::new(),
        progress: None,
        right: vec![Segment::Badge { text: "⎇ api main".into(), color: muted }, Segment::Text { text: format!("{}×{}", l.cols, l.lines), warn: false }],
        spare: Vec::new(),
        keys: None,
    };
    let frame = |term, pane: PaneView<'_, VoidListener>, status| Ui {
        tabs: vec![
            TabView { title: "~/src/api", claude: None, dot: rgb(WSL), progress: None, exited: false, activity: false, color: None },
            TabView { title: "PowerShell", claude: None, dot: rgb(PWSH), progress: None, exited: false, activity: false, color: None },
        ],
        active: 0,
        hover: None,
        panes: vec![PaneView { term, ..pane }],
        dividers: Vec::new(),
        cursor: CursorView::default(),
        link: None,
        commands: None,
        intro: None,
        toast: None,
        status,
        menu: None,
        search: None,
        agents: None,
        theme_builder: None,
        side_panel: None,
        tooltip: None,
        context_menu: None,
        maximized: false,
        focused: true,
        time: 0.3,
    };

    // Quick select: every target on screen gets a label.
    let term = term_with(QUICK, l.cols, l.lines);
    let qs = crate::quickselect::find(&term, l.lines, |_, _| true);
    let hints = qs
        .iter()
        .map(|h| nterm_render::HintView { start: (h.start.line.0 as usize, h.start.column.0), end: (h.end.line.0 as usize, h.end.column.0), label: h.label.clone(), typed: 0 })
        .collect();
    let pane = PaneView { term: &term, grid: l.grid, lines: l.lines, focused: true, marks: Vec::new(), hints, copy_cursor: None, header: None, scrollbar: None, broadcast: false, flash: 0.0, masked: Vec::new() };
    let ui = frame(&term, pane, base_status("QUICK SELECT  type a label to copy it · Shift+label types it · Esc"));
    save(dir, "quickselect.png", &r.render_to_rgba(&ui)?)?;
    drop(ui);

    // A long build, scrolled back into its output: the header names the command.
    let a = "\x1b]133;A\x07";
    let b = "\x1b]133;B\x07";
    let prompt = |code: Option<i32>| format!("{}{a}\x1b[38;2;143;180;255m~/src/api\x1b[0m \x1b[38;2;139;209;124m❯\x1b[0m {b}", code.map(|c| format!("\x1b]133;D;{c}\x07")).unwrap_or_default());
    let mut raw = format!("{}git pull\nAlready up to date.\n{}cargo test --workspace\n", prompt(None), prompt(Some(0)));
    for i in 0..60 {
        let name = ["routes::health", "routes::webhook_retry", "db::pool_reuse", "auth::token_expiry", "queue::backoff"][i % 5];
        let ok = if i == 37 { "\x1b[31mFAILED\x1b[0m" } else { "\x1b[32mok\x1b[0m" };
        raw.push_str(&format!("test {name}_{i} ... {ok}\n"));
    }
    raw.push_str("\ntest result: \x1b[31mFAILED\x1b[0m. 59 passed; 1 failed\n");
    raw.push_str(&prompt(Some(101)));
    raw.push_str("git status\nOn branch main\n");
    raw.push_str(&prompt(Some(0)));
    let mut term = Term::new(TermConfig::default(), &TermSize::new(l.cols, l.lines), VoidListener);
    let mut signals = nterm_term::Signals::default();
    let mut out = Vec::new();
    nterm_term::osc::OscScanner::default().feed(raw.replace('\n', "\r\n").as_bytes(), &mut signals, &mut out);
    Processor::<StdSyncHandler>::new().advance(&mut term, &out);
    // The test command ran 48s.
    signals.durations.push_back((2, std::time::Duration::from_millis(48_300)));
    term.scroll_display(alacritty_terminal::grid::Scroll::Delta(14));
    let header = crate::marks::header(&term, &signals).map(|h| nterm_render::HeaderView {
        command: h.command,
        detail: format!("✗ {} · {}", h.code.unwrap_or(0), crate::marks::human_duration(h.duration.unwrap_or_default())),
        failed: h.code.map(|c| c != 0),
    });
    // Copy mode, selecting the failing test's line.
    let fail_line = (0..l.lines as i32).map(|i| Line(i - 14)).find(|&line| term.bounds_to_string(Point::new(line, Column(0)), Point::new(line, Column(40))).contains("FAILED")).unwrap_or(Line(0));
    let mut cm = crate::copymode::CopyMode { cursor: Point::new(fail_line, Column(0)), anchor: None };
    cm.toggle_selection(&mut term, alacritty_terminal::selection::SelectionType::Lines);
    let copy_cursor = cm.screen_cursor(&term, l.lines);
    let marks = crate::marks::visible(&term, &signals, l.lines);
    let history = alacritty_terminal::grid::Dimensions::history_size(term.grid()) as f32;
    let total = history + l.lines as f32;
    let mut sb_marks: Vec<(f32, Rgba)> = crate::marks::prompts(&term)
        .into_iter()
        .map(|(line, n)| ((line.0 as f32 + history) / total, if signals.exit_code(n).unwrap_or(0) == 0 { p.colors[2] } else { p.colors[1] }))
        .collect();
    sb_marks.retain(|m| m.0 >= 0.0);
    let s = l.scale;
    let track = nterm_render::Rect { x: l.content.x + l.content.w - 8.0 * s, y: l.grid.y, w: (4.0 * s).round(), h: l.grid.h };
    let scrollbar = Some(nterm_render::ScrollbarView { track, thumb: ((history - 14.0) / total, l.lines as f32 / total), marks: sb_marks, alpha: 1.0 });
    let pane = PaneView { term: &term, grid: l.grid, lines: l.lines, focused: true, marks, hints: Vec::new(), copy_cursor, header, scrollbar, broadcast: false, flash: 0.0, masked: Vec::new() };
    let ui = frame(&term, pane, base_status("COPY MODE  arrows/hjkl w b e · v select · V lines · y copy · Esc"));
    save(dir, "scrollback.png", &r.render_to_rgba(&ui)?)?;
    drop(ui);

    // The theme builder, tuning midnight's accent; the terminal behind it previews live.
    let term = term_with(QUICK, l.cols, l.lines);
    let mut tb = crate::themebuilder::ThemeBuilder::new("midnight", nterm_config::themes::builtin("midnight").unwrap_or_default());
    tb.focus = crate::themebuilder::Focus::Sliders;
    tb.select_slot(5);
    tb.adjust(0, 70.0);
    let visible = l.theme_builder_rects(tb.names.len()).theme_rows.len();
    tb.keep_visible(visible);
    r.set_theme(&tb.theme);
    let pane = PaneView { term: &term, grid: l.grid, lines: l.lines, focused: true, marks: Vec::new(), hints: Vec::new(), copy_cursor: None, header: None, scrollbar: None, broadcast: false, flash: 0.0, masked: Vec::new() };
    let mut ui = frame(&term, pane, base_status("THEME midnight (edited)  ↑↓ channel · ←→ adjust · Tab themes · Ctrl+S save · Esc"));
    ui.status.right.push(Segment::Badge { text: "◐ nterm".into(), color: p.accent });
    ui.theme_builder = Some(tb.view(visible, "nterm"));
    save(dir, "themebuilder.png", &r.render_to_rgba(&ui)?)?;
    drop(ui);
    r.set_theme(&nterm_config::Theme::default());
    render_side_panels(dir, r, &frame_term(l.cols, l.lines))?;
    Ok(())
}

fn frame_term(cols: usize, lines: usize) -> Term<VoidListener> {
    term_with(QUICK, cols, lines)
}

/// The side panel: Claude sessions with agents and usage, then git.
fn render_side_panels(dir: &Path, r: &mut Renderer, term: &Term<VoidListener>) -> Result<()> {
    use nterm_claude::{ClaudeSession, Status, Subagent, ToolActivity};
    use std::time::{Duration, SystemTime};
    let now = SystemTime::now();
    let ago = |s: u64| now - Duration::from_secs(s);
    r.set_side_panel(52);
    let l = r.layout();
    let p = r.palette().clone();

    let mut a = ClaudeSession::new(ago(3 * 3600));
    a.apply(&nterm_claude::protocol::parse_json(r#"{"hook_event_name":"UserPromptSubmit","prompt":"add a side panel for agents and git","statusline":{"cost":{"total_cost_usd":3.5}}}"#)?, ago(480));
    a.title = Some("Rust terminal emulator for Windows".into());
    a.status = Status::Working;
    a.status_since = ago(95);
    a.model = Some("Opus 5.6".into());
    a.effort_level = Some("medium".into());
    a.total_cost_usd = Some(4.12);
    a.context_percent = Some(37.0);
    a.permission_mode = Some("bypassPermissions".into());
    a.running_tools = vec![ToolActivity { name: "Bash".into(), description: "Bash: cargo test --workspace".into(), tool_use_id: None, started_at: ago(12) }];
    let sub = |kind: &str, desc: &str, started: u64, finished: Option<u64>, bg: bool, act: Option<&str>| Subagent {
        agent_id: None,
        tool_use_id: None,
        description: Some(desc.into()),
        subagent_type: Some(kind.into()),
        parent: None,
        model: Some(if kind == "Explore" { "claude-haiku-5-5" } else { "claude-opus-5-6" }.into()),
        effort: None,
        started_at: ago(started),
        finished: finished.is_some(),
        finished_at: finished.map(ago),
        background: bg,
        activity: act.map(String::from),
        updated_at: ago(5),
    };
    a.subagents = vec![
        sub("general-purpose", "Persist phase B window values", 1900, None, true, Some("Bash: kubectl get pods")),
        sub("Explore", "Find the usage endpoint", 400, None, false, Some("Grep oauth/usage")),
        sub("Plan", "Design the git panel", 3000, Some(2400), false, None),
    ];
    // One that asks something.
    let mut b = ClaudeSession::new(ago(7200));
    b.apply(
        &nterm_claude::protocol::parse_json(
            r#"{"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion","tool_use_id":"q","tool_input":{"questions":[{
                "question":"The users table has 4 million rows. Should the migration run online or in one go?",
                "options":[{"label":"Online, in batches of 10,000"},{"label":"In one go, in the nightly window"}]}]}}"#,
        )?,
        ago(60),
    );
    // In full, as its hook has it: the first option is picked.
    let ask = nterm_claude::answer::Ask::parse(
        "ask".into(),
        r#"{"session_id":"","questions":[{
            "question":"The users table has 4 million rows. Should the migration run online or in one go?","header":"Migration","multiSelect":false,
            "options":[{"label":"Online, in batches of 10,000","description":"Takes about an hour; the API stays up."},
                {"label":"In one go, in the nightly window","description":"Four minutes with the table locked."}]}]}"#
            .as_bytes(),
        "",
    );
    let mut answering = None;
    crate::answering::follow(&mut answering, Some(&b), true, SystemTime::now());
    if let Some((a, open)) = answering.as_mut().and_then(|a| a.look().map(|open| (a, open))) {
        a.found(open, ask);
        a.choose(Path::new("ask"), 0, 0);
    }
    b.model = Some("Sonnet 5.6".into());
    b.effort_level = Some("low".into());
    b.total_cost_usd = Some(0.87);
    b.context_percent = Some(12.0);
    // An hour of each: (minutes ago, status), oldest first.
    let history = |steps: &[(u64, Status)]| steps.iter().map(|&(m, s)| (ago(m * 60), s)).collect();
    use Status::{Idle, WaitingForInput as Wait, Working as Work};
    a.timeline = history(&[(70, Idle), (58, Work), (41, Wait), (38, Work), (24, Idle), (20, Work), (9, Wait), (8, Work)]);
    a.status_since = ago(8 * 60);
    b.timeline = history(&[(64, Work), (49, Idle), (31, Work), (27, Wait), (25, Work), (6, Idle), (4, Work), (1, Wait)]);
    b.status_since = ago(60);
    // One whose turn is over while a workflow and an agent run on.
    let mut c = ClaudeSession::new(ago(5000));
    let mut events = vec![r#"{"hook_event_name":"UserPromptSubmit","prompt":"check the docs against the code"}"#.to_string()];
    events.extend((0..9).map(|i| format!(r#"{{"hook_event_name":"SubagentStart","agent_id":"w{i}","agent_type":"workflow-subagent"}}"#)));
    events.extend((0..6).map(|i| format!(r#"{{"hook_event_name":"SubagentStop","agent_id":"w{i}","agent_type":"workflow-subagent"}}"#)));
    events.push(r#"{"hook_event_name":"SubagentStart","agent_id":"x","agent_type":"Explore"}"#.into());
    events.push(r#"{"hook_event_name":"PreToolUse","agent_id":"x","agent_type":"Explore","tool_name":"Read","tool_input":{"file_path":"docs/setup.md"},"model":"claude-haiku-5-5"}"#.into());
    events.push(
        r#"{"hook_event_name":"Stop","background_tasks":[{"id":"w","type":"workflow","name":"docs-check"},{"id":"x","type":"subagent"}],
            "statusline":{"model":{"id":"claude-opus-5-6","display_name":"Opus 5.6"},"effort":{"level":"high"},"fast_mode":true}}"#
            .into(),
    );
    for e in events {
        c.apply(&nterm_claude::protocol::parse_json(&e)?, ago(150));
    }
    c.total_cost_usd = Some(1.36);
    c.context_percent = Some(21.0);
    c.timeline = history(&[(62, Idle), (31, Work), (22, Status::Background), (16, Work), (12, Status::Background)]);
    c.status_since = ago(12 * 60);
    // Two that are done: one you haven't looked at yet, and one that has long been idle.
    let done = |steps: &[&str], id: &str, model: &str, idle: u64| -> Result<ClaudeSession> {
        let mut x = ClaudeSession::new(ago(6000));
        for e in steps {
            x.apply(&nterm_claude::protocol::parse_json(e)?, ago(idle));
        }
        x.model = Some(model.into());
        x.session_id = Some(id.into());
        x.context_percent = Some(18.0);
        Ok(x)
    };
    let mut d = done(
        &[
            r#"{"hook_event_name":"UserPromptSubmit","prompt":"add dark mode","statusline":{"cost":{"total_cost_usd":0.44}}}"#,
            r#"{"hook_event_name":"Stop","last_assistant_message":"Dark mode follows the system setting now, and the header has a switch for it.","statusline":{"cost":{"total_cost_usd":0.93}}}"#,
        ],
        "d",
        "Opus 5.6",
        3 * 60,
    )?;
    d.timeline = history(&[(62, Idle), (21, Work), (3, Idle)]);
    let mut e = done(
        &[
            r#"{"hook_event_name":"UserPromptSubmit","prompt":"why is CI red?"}"#,
            r#"{"hook_event_name":"Stop","last_assistant_message":"The Windows job runs out of disk space: the cache grew to 9 GB.","statusline":{"cost":{"total_cost_usd":0.21}}}"#,
        ],
        "e",
        "Sonnet 5.6",
        84 * 60,
    )?;
    e.timeline = history(&[(84, Idle)]);
    let repo = |name: &str, branch: &str, pr: Option<(u64, u32, u32)>| {
        Some(nterm_git::RepoStatus {
            root: format!("/home/you/src/{name}").into(),
            name: name.into(),
            head: nterm_git::Head::Branch(branch.into()),
            remote: None,
            pr: pr.map(|(number, ..)| nterm_git::PullRequest { number, title: String::new(), draft: false, url: format!("https://github.com/you/{name}/pull/{number}") }),
            checks: pr.map(|(_, passed, failed)| nterm_git::Checks::from_counts(passed, failed, 0)),
            github_error: None,
        })
    };
    // Started with Ctrl+Shift+N, in a worktree.
    let agent = repo("web", "worktree-follow-the-system-dark-mode", Some((12, 9, 0)))
        .map(|web| nterm_git::RepoStatus { root: "/home/you/src/web/.claude/worktrees/follow-the-system-dark-mode".into(), name: "follow-the-system-dark-mode".into(), ..web });
    fn row<'a>(tab: usize, title: &str, session: &'a ClaudeSession, repo: Option<nterm_git::RepoStatus>) -> crate::sidepanel::AgentRow<'a> {
        crate::sidepanel::AgentRow { pane: tab as u64, place: (tab, None), tab: title.into(), session, unread: false, repo, answering: None }
    }
    let rows = vec![
        row(1, "~/src/nterm", &a, repo("nterm", "side-panel", Some((48, 5, 1)))),
        crate::sidepanel::AgentRow { answering: answering.as_ref(), ..row(2, "~/src/api", &b, repo("api", "users-table", None)) },
        crate::sidepanel::AgentRow { unread: true, ..row(3, "follow-the-system-dark-mode", &d, agent) },
        row(4, "~/src/nterm", &e, repo("nterm", "side-panel", Some((48, 5, 1)))),
        row(5, "~/src/docs", &c, repo("docs", "main", None)),
    ];
    let usage = crate::usage::Usage {
        limits: vec![
            crate::usage::Limit { label: "5 hours".into(), percent: 23.0, resets_at: Some(chrono::Local::now() + chrono::Duration::minutes(134)) },
            crate::usage::Limit { label: "Week".into(), percent: 9.9, resets_at: Some(chrono::Local::now() + chrono::Duration::days(6)) },
        ],
        fetched_at: Some(ago(60)),
        error: None,
        seen_at: None,
    };
    let content = crate::sidepanel::agents(&p, &usage, &rows, &[], 52, now);
    let pane = PaneView { term, grid: l.grid, lines: l.lines, focused: true, marks: Vec::new(), hints: Vec::new(), copy_cursor: None, header: None, scrollbar: None, broadcast: false, flash: 0.0, masked: Vec::new() };
    let side = |items, tab: SideTab| nterm_render::SidePanelView { tabs: SideTab::labels(), active: tab.index(), items, ..Default::default() };
    let agent_tabs = [("~/src/nterm", ClaudeMark::Working), ("~/src/api", ClaudeMark::NeedsInput), ("follow-the-system-dark-mode", ClaudeMark::Done), ("~/src/nterm", ClaudeMark::Idle), ("~/src/docs", ClaudeMark::Background)]
        .map(|(title, mark)| TabView { title, claude: Some(mark), dot: rgb(WSL), progress: None, exited: false, activity: false, color: None })
        .into();
    let mut ui = Ui {
        tabs: agent_tabs,
        active: 0,
        hover: None,
        panes: vec![pane],
        dividers: Vec::new(),
        cursor: CursorView::default(),
        link: None,
        commands: None,
        intro: None,
        toast: None,
        status: StatusView { dot: Some(rgb(WSL)), right: vec![Segment::Badge { text: "week 10%".into(), color: nterm_render::palette::mix(p.chrome, p.foreground, 0.5) }, Segment::Badge { text: "1 needs you · 1 done".into(), color: p.colors[3] }, Segment::Badge { text: "◐ nterm".into(), color: p.accent }], ..Default::default() },
        menu: None,
        search: None,
        agents: None,
        theme_builder: None,
        side_panel: Some(side(content.items, SideTab::Agents)),
        tooltip: None,
        context_menu: None,
        maximized: false,
        focused: true,
        time: 0.3,
    };
    save(dir, "sidepanel.png", &r.render_to_rgba(&ui)?)?;

    // Hooks from an older nterm, and limits only a session's status line knows.
    c.mark_quiet(now + Duration::from_secs(1200), Duration::from_secs(900));
    let usage = crate::usage::Usage { error: Some("Claude login expired".into()), seen_at: Some(ago(95)), ..usage };
    let rows = vec![row(1, "~/src/docs", &c, repo("docs", "main", None))];
    let outdated = [crate::claude::HookPlace::Local, crate::claude::HookPlace::Wsl("Ubuntu".into())];
    ui.side_panel = Some(side(crate::sidepanel::agents(&p, &usage, &rows, &outdated, 52, now).items, SideTab::Agents));
    save(dir, "sidepanel-outdated.png", &r.render_to_rgba(&ui)?)?;

    ui.tabs.truncate(1);
    ui.status.right.remove(1);
    let snap: Result<nterm_git::cli::Snapshot, String> = Ok(nterm_git::cli::Snapshot {
        branch: "side-panel".into(),
        upstream: Some("origin/side-panel".into()),
        ahead: 2,
        behind: 0,
        unborn: false,
        root: Some("/home/you/src/nterm".into()),
        changes: vec![
            nterm_git::cli::Change { code: " M".into(), path: "crates/nterm/src/app.rs".into() },
            nterm_git::cli::Change { code: " M".into(), path: "crates/nterm-render/src/view.rs".into() },
            nterm_git::cli::Change { code: "A ".into(), path: "crates/nterm/src/sidepanel.rs".into() },
            nterm_git::cli::Change { code: "??".into(), path: "crates/nterm/src/usage.rs".into() },
        ],
        commits: vec![
            ("7c1e2a9".into(), "0.8.0: Hyper's look, sharper text, screenshot paste".into(), "2 hours ago".into()),
            ("a41f0d3".into(), "0.7.2: theme builder fixes, theme in the status bar".into(), "3 hours ago".into()),
            ("5b0c9e1".into(), "0.7.1: Hyper's pane keys".into(), "4 hours ago".into()),
        ],
        branches: vec!["side-panel".into(), "main".into(), "kitty-keys".into()],
        stashes: 1,
    });
    let content = crate::sidepanel::git(&p, &crate::sidepanel::GitInfo { status: None, snap: Some(&snap), ready: true, marked: true, viewer: false, shell: nterm_config::ProfileKind::Wsl, loading: false, dir: Some("/home/you/src/nterm"), pinned: false, repos: &[] });
    ui.side_panel = Some(nterm_render::SidePanelView { hover: Some(nterm_render::SideHit::Button(4, 1)), ..side(content.items, SideTab::Git) });
    save(dir, "gitpanel.png", &r.render_to_rgba(&ui)?)?;

    use nterm_git::actions::{Deployment, Job, RepoActions, Run, RunState};
    let run = |id: u64, workflow: &str, title: &str, branch: &str, state, started: u64, took: u64, jobs| Run {
        id,
        workflow: workflow.into(),
        title: title.into(),
        branch: branch.into(),
        event: "push".into(),
        actor: "you".into(),
        number: id,
        state,
        url: String::new(),
        started_at: Some(ago(started)),
        updated_at: Some(ago(started.saturating_sub(took))),
        jobs,
    };
    let job = |name: &str, state, step: &str, done, steps| Job { name: name.into(), state, step: Some(step.into()), steps_done: done, steps };
    let actions = nterm_git::actions::Snapshot {
        repos: vec![
            RepoActions {
                repo: nterm_git::GitHubRepo { owner: "you".into(), repo: "nterm".into() },
                runs: vec![
                    run(
                        212,
                        "Release",
                        "0.9.4: CI/CD panel",
                        "v0.9.4",
                        RunState::Running,
                        95,
                        95,
                        vec![job("windows", RunState::Running, "cargo build --release", 4, 9), job("linux", RunState::Success, "upload", 9, 9), job("macos", RunState::Queued, "set up job", 0, 8)],
                    ),
                    run(211, "CI", "0.9.4: CI/CD panel", "main", RunState::Success, 600, 312, Vec::new()),
                    run(210, "CI", "fix: wrap long lines in the panel", "side-panel", RunState::Failure, 3600, 141, Vec::new()),
                    run(209, "CI", "0.9.3: git panel for WSL dirs", "main", RunState::Success, 7200, 298, Vec::new()),
                ],
                deployments: vec![Deployment { id: 1, environment: "github-pages".into(), reference: "main".into(), sha: "b67a644".into(), creator: "you".into(), created_at: Some(ago(7000)), state: "success".into(), url: None }],
                error: None,
                fetched_at: Some(ago(4)),
                discovered: false,
            },
            RepoActions {
                repo: nterm_git::GitHubRepo { owner: "you".into(), repo: "api".into() },
                runs: vec![run(88, "Deploy", "Bump the API version", "main", RunState::Success, 5400, 410, Vec::new())],
                deployments: vec![Deployment { id: 2, environment: "production".into(), reference: "main".into(), sha: "3f9a1c2".into(), creator: "you".into(), created_at: Some(ago(5000)), state: "success".into(), url: None }],
                error: None,
                fetched_at: Some(ago(4)),
                discovered: true,
            },
        ],
        busy: false,
        note: None,
        discover: true,
        discover_error: None,
    };
    let here = nterm_git::RepoStatus {
        root: "/home/you/src/nterm".into(),
        name: "nterm".into(),
        head: nterm_git::Head::Branch("side-panel".into()),
        remote: Some(nterm_git::GitHubRepo { owner: "you".into(), repo: "nterm".into() }),
        pr: Some(nterm_git::PullRequest { number: 48, title: "Wrap long lines in the side panel".into(), draft: false, url: String::new() }),
        checks: Some(nterm_git::Checks::from_counts(5, 1, 0)),
        github_error: None,
    };
    let content = crate::sidepanel::ci(&p, &actions, Some(&here), now);
    ui.side_panel = Some(side(content.items, SideTab::Ci));
    save(dir, "cipanel.png", &r.render_to_rgba(&ui)?)?;

    use nterm_git::runners::{Host, Runner, Snapshot as RunnerSnap};
    let runner = |org: &str, name: &str, busy_mins: Option<u64>, today_mins: u64, online: bool| Runner {
        org: org.into(),
        id: 1,
        name: name.into(),
        online,
        busy: busy_mins.is_some(),
        labels: Vec::new(),
        busy_since: busy_mins.map(|m| ago(m * 60)),
        busy_today: Duration::from_secs(today_mins * 60),
    };
    // A day's shape: quiet early, a morning wave, a lull, an afternoon push.
    let wave = |cap: f32, phase: f32| -> Vec<Option<u16>> {
        (0..nterm_git::runners::SERIES_SLOTS)
            .map(|i| {
                let t = i as f32 / 6.0 + phase;
                let v = cap * (0.5 + 0.5 * (t * 1.1).sin()).powf(1.6) * (0.35 + 0.65 * (t * 2.7).cos().abs());
                (i >= 3).then_some(v.round() as u16)
            })
            .collect()
    };
    let runners = RunnerSnap {
        hosts: vec![
            Host {
                name: "run3".into(),
                runners: vec![
                    runner("acme", "api-ci-run3-1", Some(14), 192, true),
                    runner("acme", "api-ci-run3-2", Some(6), 171, true),
                    runner("acme-labs", "labs-run3-1", Some(2), 64, true),
                    runner("acme", "web-deploy-run3", None, 38, true),
                    runner("acme", "api-ci-run3-3", None, 120, true),
                    runner("acme", "api-ci-run3-4", None, 0, false),
                ],
                series: wave(5.0, 0.0),
            },
            Host { name: "ci-vm-0001".into(), runners: vec![runner("acme", "ci-vm-0001-1", Some(9), 233, true), runner("acme", "ci-vm-0001-2", Some(1), 207, true)], series: wave(2.0, 1.3) },
            Host {
                name: "run1".into(),
                runners: vec![runner("acme", "run1-01", None, 41, true), runner("acme", "run1-02", None, 12, true), runner("acme-labs", "labs-run1-1", None, 0, true)],
                series: wave(2.0, 2.6),
            },
        ],
        orgs: vec!["acme".into(), "acme-labs".into()],
        no_access: Vec::new(),
        error: None,
        checked: Some(ago(4)),
        counting_since: Some(ago(9 * 3600)),
        loading: false,
        series: wave(9.0, 0.4),
    };
    let content = crate::sidepanel::runners(&p, &runners, &["run1".to_string()].into(), now);
    ui.side_panel = Some(side(content.items, SideTab::Runners));
    save(dir, "runnerspanel.png", &r.render_to_rgba(&ui)?)?;

    use crate::a32::{Fleet, Instance, Job as A32Job};
    let agent = |dir: &str, mins: u64| A32Job { id: String::new(), kind: "claude".into(), what: dir.into(), cwd: String::new(), model: Some("opus-5-6".into()), started_at: Some(ago(mins * 60)) };
    let inst = |name: &str, plan: &str, status: &str, cpu, mem, disk, jobs| Instance {
        id: format!("i-{name}"),
        name: name.into(),
        plan: plan.into(),
        status: status.into(),
        message: String::new(),
        suspended: false,
        hourly_uc: 0.0,
        last_active: Some(ago(3 * 3600)),
        url: String::new(),
        cpu,
        memory: mem,
        disk,
        jobs,
    };
    let fleet = Fleet {
        instances: vec![
            inst(
                "build-box",
                "max-40gb",
                "running",
                Some((8.8, 16.0)),
                Some((5.1e9, 17.2e9)),
                Some((24.3e9, 42.1e9)),
                vec![agent("api_142", 12), agent("web_88", 4), A32Job { id: String::new(), kind: "exec".into(), what: "cargo test --workspace".into(), cwd: String::new(), model: None, started_at: Some(ago(40)) }],
            ),
            inst("review", "pro-40gb", "running", Some((14.6, 16.0)), Some((12.9e9, 17.2e9)), Some((3.4e9, 42.1e9)), vec![agent("api_139", 31)]),
            inst("scratch", "pro-40gb", "asleep", None, None, Some((11.9e9, 42.1e9)), Vec::new()),
        ],
        workspace: Some("Personal".into()),
        balance: Some("€18.40".into()),
        spend: Some("€0.086/h".into()),
        fetched_at: Some(ago(3)),
        base: "https://app.a32.es".into(),
        ..Fleet::default()
    };
    let content = crate::sidepanel::a32(&p, &fleet, now);
    ui.side_panel = Some(side(content.items, SideTab::A32));
    save(dir, "a32panel.png", &r.render_to_rgba(&ui)?)?;

    let secrets = crate::vault::Secrets {
        vault: crate::vault::VaultView {
            addr: Some("https://vault.internal:8200".into()),
            identity: Some("oidc-you · 7h59m left".into()),
            path: "secret/api/".into(),
            keys: vec!["db".into(), "stripe".into(), "staging/".into()],
            open: Some(("secret/api/db".into(), vec!["password".into(), "username".into()])),
            ..Default::default()
        },
        lastpass: crate::vault::LastPassView {
            installed: Some(true),
            logged_in: true,
            entries: vec![
                ("1".into(), "AWS root".into(), "Infra".into()),
                ("2".into(), "Cloudflare".into(), "Infra".into()),
                ("3".into(), "Grafana admin".into(), "Infra".into()),
                ("4".into(), "Gmail".into(), "Personal".into()),
            ],
            folder: Some("Infra".into()),
            selected: Some("2".into()),
            ..Default::default()
        },
        busy: false,
    };
    let content = crate::sidepanel::vault(&p, &secrets);
    let shown = term_with(
        "\x1b[38;2;137;180;250m~/src/api\x1b[0m \x1b[38;2;166;227;161m❯\x1b[0m echo \"postgres://api:$DB_PASSWORD@db:5432/api\"\r\npostgres://api:s3cr3t-pa55-xyz@db:5432/api\r\n\x1b[38;2;137;180;250m~/src/api\x1b[0m \x1b[38;2;166;227;161m❯\x1b[0m ",
        l.cols,
        l.lines,
    );
    let masked = crate::app::mask_view(&shown, l.lines, &["s3cr3t-pa55-xyz".to_string()]);
    ui.panes = vec![PaneView { term: &shown, grid: l.grid, lines: l.lines, focused: true, marks: Vec::new(), hints: Vec::new(), copy_cursor: None, header: None, scrollbar: None, broadcast: false, flash: 0.0, masked }];
    ui.side_panel = Some(side(content.items, SideTab::Vault));
    save(dir, "vaultpanel.png", &r.render_to_rgba(&ui)?)?;

    drop(ui);
    r.set_side_panel(0);
    Ok(())
}

/// Every built-in theme, tiled 3×3.
fn render_themes(dir: &Path) -> Result<()> {
    let gap = 16u32;
    // As square a grid as the themes allow.
    let n = nterm_config::themes::NAMES.len() as u32;
    let cols = (n as f32).sqrt().ceil() as u32;
    let rows = n.div_ceil(cols);
    let (tw, th) = ((W - (cols - 1) * gap) / cols, (H - (rows - 1) * gap) / rows);
    let mut out = vec![0u8; (W * H * 4) as usize];
    for (k, name) in nterm_config::themes::NAMES.iter().enumerate() {
        let mut config = Config::default();
        config.theme.name = name.to_string();
        let mut r = pollster::block_on(Renderer::headless(tw, th, 1.0, &config))?;
        let l = r.layout();
        let term = term_with(THEME_SAMPLE, l.cols, l.lines);
        let p = r.palette();
        let muted = nterm_render::palette::mix(p.chrome, p.foreground, 0.6);
        let scene = Ui {
            tabs: vec![
                TabView { title: name, claude: None, dot: p.accent, progress: None, exited: false, activity: false, color: None },
            ],
            active: 0,
            hover: None,
            panes: vec![PaneView { term: &term, grid: l.grid, lines: l.lines, focused: true, marks: Vec::new(), hints: Vec::new(), copy_cursor: None, header: None, scrollbar: None, broadcast: false, flash: 0.0, masked: Vec::new() }],
            dividers: Vec::new(),
            cursor: CursorView::default(),
            link: None,
            commands: None,
            intro: None,
            toast: None,
            status: StatusView {
                dot: Some(p.accent),
                badge: None,
                left: "~/src/nterm".into(),
                progress: None,
                right: vec![
                    Segment::Badge { text: "⎇ main".into(), color: muted },
                    Segment::Badge { text: "#42 ✓".into(), color: p.colors[2] },
                ],
                spare: Vec::new(),
        keys: None,
            },
            menu: None,
            search: None,
            agents: None,
            theme_builder: None,
        side_panel: None,
            tooltip: None,
            context_menu: None,
            maximized: false,
            focused: true,
            time: 0.3,
        };
        let mut px = r.render_to_rgba(&scene)?;
        for a in px.iter_mut().skip(3).step_by(4) {
            *a = 255;
        }
        round_corners(&mut px, tw, th, 8.0);
        let (ox, oy) = ((k as u32 % cols) * (tw + gap), (k as u32 / cols) * (th + gap));
        for y in 0..th {
            let src = (y * tw * 4) as usize;
            let dst = (((oy + y) * W + ox) * 4) as usize;
            out[dst..dst + (tw * 4) as usize].copy_from_slice(&px[src..src + (tw * 4) as usize]);
        }
    }
    let file = std::fs::File::create(dir.join("themes.png"))?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), W, H);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::High);
    enc.write_header()?.write_image_data(&out)?;
    Ok(())
}

pub fn run(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let config = Config::default();
    let mut r = pollster::block_on(Renderer::headless(W, H, SCALE, &config))?;
    let layout = r.layout();
    let term = term_with(SESSION, layout.cols, layout.lines);

    // Hover the PR link, as if Ctrl were held over it.
    let link_line = SESSION.lines().position(|l| l.contains("pull/42")).unwrap_or(0) as i32;
    let link = crate::links::link_at(&term, Point::new(Line(link_line), Column(30))).map(|l| (l.start, l.end));

    let base = |time| Scene { term: &term, claude: Some(ClaudeMark::Working), link: None, commands: None, search: None, agents: None, intro: None, time };

    let hero = ui(&r, Scene { link, ..base(0.3) });
    save(dir, "hero.png", &r.render_to_rgba(&hero)?)?;
    drop(hero);

    // Hovering the PR link shows where it goes; a right-click menu next to it.
    {
        let l = r.layout();
        let mut scene = ui(&r, Scene { link: None, ..base(0.3) });
        if let Some((start, _)) = link {
            let anchor = nterm_render::Rect { x: l.grid.x + start.column.0 as f32 * l.cell_w, y: l.grid.y + start.line.0 as f32 * l.cell_h, w: l.cell_w, h: l.cell_h };
            scene.tooltip = Some(nterm_render::TooltipView {
                anchor,
                title: Some("#42 Ctrl+click links and a command palette".into()),
                text: "https://github.com/vele/nterm/pull/42".into(),
                hint: "Open pull request by vele · +412 −37 · ✓ checks pass · Ctrl+click to open".into(),
            });
        }
        let items = [
            ("Open link", "Ctrl+click", true),
            ("Copy link address", "", true),
            ("Copy", "Ctrl+C", false),
            ("Paste", "Ctrl+V", true),
            ("Select all", "", true),
            ("Search…", "Ctrl+Shift+F", true),
            ("Split right", "Ctrl+Shift+D", true),
            ("Split down", "Ctrl+Shift+E", true),
            ("Close tab", "Ctrl+Shift+W", true),
            ("Clear scrollback", "", true),
        ];
        scene.context_menu = Some(nterm_render::ContextMenuView {
            x: l.grid.x + 96.0 * l.cell_w,
            y: l.grid.y + 3.0 * l.cell_h,
            items: items.iter().map(|(a, b, c)| (a.to_string(), b.to_string(), *c)).collect(),
            selected: Some(1),
        });
        save(dir, "links.png", &r.render_to_rgba(&scene)?)?;
    }
    render_tools(dir, &mut r)?;

    let agents = AgentsView {
        selected: 0,
        sessions: vec![
            AgentSessionView {
                tab: "~/src/nterm".into(),
                mark: ClaudeMark::Working,
                headline: "Edit crates/nterm/src/app.rs".into(),
                detail: "Opus 5.6 · medium · $0.42 · 37% context · working for 4m12s · “add ctrl+click links and a command palette”".into(),
                subagents: vec![
                    ("Command palette — Reading crates/nterm/src/app.rs".into(), true, "1m48s".into()),
                    ("Link detection".into(), false, "done in 1m03s".into()),
                ],
            },
            AgentSessionView {
                tab: "~/src/api".into(),
                mark: ClaudeMark::NeedsInput,
                headline: "Claude needs your permission to use Bash".into(),
                detail: "Sonnet 5.6 · low · $0.08 · 12% context · needs input for 0m21s · “migrate the users table”".into(),
                subagents: vec![],
            },
            AgentSessionView {
                tab: "~/src/docs".into(),
                mark: ClaudeMark::Background,
                headline: "waiting on 1 agent, 1 workflow".into(),
                detail: "Opus 5.6 · high · fast · $1.36 · 21% context · waiting for 2m30s · “check the docs against the code”".into(),
                subagents: vec![
                    ("workflow docs-check: 3 running, 6 done".into(), true, String::new()),
                    ("Explore (Haiku 5.5) — Read setup.md".into(), true, "2m30s".into()),
                ],
            },
        ],
    };
    let scene = ui(&r, Scene { agents: Some(agents), ..base(0.3) });
    save(dir, "agents.png", &r.render_to_rgba(&scene)?)?;
    drop(scene);

    let commands = crate::commands::actions();
    let mut list: Vec<crate::commands::Command> = ["Ubuntu", "PowerShell", "Git Bash", "Command Prompt"]
        .iter()
        .zip([WSL, PWSH, BASH, 0x9aa3b5])
        .enumerate()
        .map(|(i, (name, c))| crate::commands::Command {
            dot: Some(rgb(c)),
            ..crate::commands::Command::new(format!("New tab: {name}"), if i == 0 { "Ctrl+Shift+T" } else { "" }, crate::commands::Action::NewTab(i))
        })
        .collect();
    list.extend(commands);
    let query = "se";
    let items = crate::commands::filter(&list, query).into_iter().map(|(_, i)| i).collect();
    let scene = ui(&r, Scene { commands: Some(CommandsView { query, placeholder: crate::app::PALETTE_PLACEHOLDER, items, selected: 0 }), ..base(0.2) });
    save(dir, "palette.png", &r.render_to_rgba(&scene)?)?;
    drop(scene);

    let results = vec![
        HistoryRow { when: "14:03:22  2h13m ago".into(), profile: "Ubuntu".into(), text: "error[E0502]: cannot borrow `self.state` as immutable because it is also borrowed".into() },
        HistoryRow { when: "11:47:09  4h29m ago".into(), profile: "PowerShell".into(), text: "error: linking with `x86_64-w64-mingw32-gcc` failed: exit status: 1".into() },
        HistoryRow { when: "yesterday 18:20".into(), profile: "Ubuntu".into(), text: "npm error code ERESOLVE: unable to resolve dependency tree".into() },
        HistoryRow { when: "Tue 09:12".into(), profile: "Git Bash".into(), text: "error: failed to push some refs to 'github.com:vele/nterm.git'".into() },
    ];
    let context = vec![
        ("14:03:21".into(), "   Compiling nterm v0.1.0 (crates/nterm)".into(), false),
        ("14:03:22".into(), "error[E0502]: cannot borrow `self.state` as immutable because it is also borrowed".into(), true),
        ("14:03:22".into(), "    --> crates/nterm/src/app.rs:1290:31".into(), false),
        ("14:03:22".into(), "1241 |         let Some(state) = self.state.as_mut() else { return };".into(), false),
    ];
    let search = SearchView {
        query: "error",
        history_mode: true,
        status: "48 lines across 9 days".into(),
        matches: vec![],
        current: None,
        results,
        selected: 0,
        context,
    };
    let scene = ui(&r, Scene { search: Some(search), ..base(0.2) });
    save(dir, "history.png", &r.render_to_rgba(&scene)?)?;
    drop(scene);

    // Split panes: Claude on the left, tests and git on the right.
    {
        use crate::panes::{Dir, Node};
        let mut tree = Node::Leaf(1);
        tree.split(1, 2, Dir::Right);
        tree.split(2, 3, Dir::Down);
        tree.set_ratio(&[], 0.56);
        let (rects, dividers) = tree.layout(layout.content, crate::panes::gap(layout.cell_w));
        let texts = [SPLIT_CLAUDE, SPLIT_TESTS, SPLIT_GIT];
        let terms: Vec<_> = rects
            .iter()
            .map(|&(id, r)| {
                let (grid, cols, lines) = layout.fit(crate::panes::padded(r, layout.content, layout.cell_w));
                (term_with(texts[id as usize - 1], cols, lines), grid, lines, id == 1)
            })
            .collect();
        let mut scene = ui(&r, base(0.3));
        // The git pane's finished command gets its ✓ mark in the gutter.
        let marks = |i: usize| if i == 2 { vec![(0, 0)] } else { Vec::new() };
        scene.panes = terms.iter().enumerate().map(|(i, (t, grid, lines, focused))| PaneView { term: t, grid: *grid, lines: *lines, focused: *focused, marks: marks(i), hints: Vec::new(), copy_cursor: None, header: None, scrollbar: None, broadcast: false, flash: 0.0, masked: Vec::new() }).collect();
        scene.dividers = dividers.iter().map(|d| d.rect).collect();
        // Just split.
        scene.status.keys = Some("Ctrl+Shift+E".into());
        save(dir, "panes.png", &r.render_to_rgba(&scene)?)?;
    }

    // The intro as an animated PNG, at a smaller size to keep the file light.
    let (aw, ah) = (960, 600);
    let mut small = pollster::block_on(Renderer::headless(aw, ah, 1.0, &config))?;
    let fps = 25.0;
    let frames = (INTRO_SECONDS * fps) as usize;
    let mut pixels = Vec::with_capacity(frames);
    let small_layout = small.layout();
    let small_term = term_with(SESSION, small_layout.cols, small_layout.lines);
    for i in 0..frames {
        let t = i as f32 / fps;
        let scene = ui(&small, Scene { term: &small_term, intro: Some(t), time: t, ..base(t) });
        pixels.push(small.render_to_rgba(&scene)?);
    }
    save_apng(&dir.join("intro.png"), aw, ah, &pixels, fps)?;
    if let Ok(t) = std::env::var("NTERM_DEMO_INTRO_AT") {
        let t: f32 = t.parse().unwrap_or(1.0);
        let probe = ui(&r, Scene { intro: Some(t), ..base(t) });
        save(dir, "intro-at.png", &r.render_to_rgba(&probe)?)?;
    }
    let still = ui(&r, Scene { intro: Some(1.6), ..base(1.6) });
    save(dir, "intro-still.png", &r.render_to_rgba(&still)?)?;
    render_themes(dir)?;
    println!("wrote hero.png, agents.png, palette.png, history.png, panes.png, links.png, quickselect.png, scrollback.png, themebuilder.png, sidepanel.png, gitpanel.png, themes.png, intro.png, intro-still.png to {}", dir.display());
    Ok(())
}

/// Rounded window corners, like Windows 11 draws them.
fn round_corners(px: &mut [u8], w: u32, h: u32, radius: f32) {
    for y in 0..h {
        for x in 0..w {
            let cx = if (x as f32) < radius { radius } else if (x as f32) > w as f32 - radius { w as f32 - radius } else { continue };
            let cy = if (y as f32) < radius { radius } else if (y as f32) > h as f32 - radius { h as f32 - radius } else { continue };
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            let a = (radius - d + 0.5).clamp(0.0, 1.0);
            let i = ((y * w + x) * 4 + 3) as usize;
            px[i] = (px[i] as f32 * a) as u8;
        }
    }
}

fn save(dir: &Path, name: &str, rgba: &[u8]) -> Result<()> {
    let mut px = rgba.to_vec();
    for a in px.iter_mut().skip(3).step_by(4) {
        *a = 255;
    }
    round_corners(&mut px, W, H, 10.0 * SCALE);
    let file = std::fs::File::create(dir.join(name))?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), W, H);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::High);
    enc.write_header()?.write_image_data(&px)?;
    Ok(())
}

fn save_apng(path: &Path, w: u32, h: u32, frames: &[Vec<u8>], fps: f32) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::High);
    enc.set_animated(frames.len() as u32, 0)?;
    enc.set_frame_delay(100, (fps * 100.0) as u16)?;
    let mut writer = enc.write_header()?;
    for f in frames {
        let mut px = f.clone();
        for a in px.iter_mut().skip(3).step_by(4) {
            *a = 255;
        }
        round_corners(&mut px, w, h, 10.0);
        writer.write_image_data(&px)?;
    }
    writer.finish()?;
    Ok(())
}
