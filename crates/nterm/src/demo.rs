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
  \x1b[2m⏵⏵ accept edits on · 2 agents\x1b[0m\x1b[2A\x1b[5G";

fn term_with(text: &str, cols: usize, lines: usize) -> Term<VoidListener> {
    let mut term = Term::new(TermConfig::default(), &TermSize::new(cols, lines), VoidListener);
    let bytes = text.replace('\n', "\r\n");
    Processor::<StdSyncHandler>::new().advance(&mut term, bytes.as_bytes());
    term
}

fn tabs(claude: Option<ClaudeMark>) -> Vec<TabView<'static>> {
    vec![
        TabView { title: "~/src/nterm", claude, dot: rgb(WSL), progress: None, exited: false, activity: false },
        TabView { title: "cargo build --release", claude: None, dot: rgb(PWSH), progress: Some(Progress::Normal(64)), exited: false, activity: false },
        TabView { title: "~/src/api", claude: Some(ClaudeMark::NeedsInput), dot: rgb(WSL), progress: None, exited: false, activity: true },
        TabView { title: "Git Bash", claude: None, dot: rgb(BASH), progress: None, exited: false, activity: false },
    ]
}

fn status(palette_green: Rgba, muted: Rgba) -> StatusView {
    StatusView {
        dot: Some(rgb(WSL)),
        badge: Some(("✳ Opus 5.5 · Edit app.rs · 1 agent · $0.42 · 37% ctx".into(), CLAUDE_COLOR)),
        left: "~/src/nterm".into(),
        progress: None,
        right: vec![
            Segment::Badge { text: "⎇ nterm main".into(), color: muted },
            Segment::Badge { text: "#42 ✓".into(), color: palette_green },
            Segment::Meter { label: "CPU".into(), value: 0.23, text: " 23%".into() },
            Segment::Meter { label: "RAM".into(), value: 0.41, text: "13.1G/32.0G".into() },
            Segment::Text { text: "WSL 3.2G".into(), warn: false },
        ],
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
        panes: vec![PaneView { term: scene.term, grid: r.layout().grid, lines: r.layout().lines, focused: true, marks: Vec::new() }],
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

/// Every built-in theme, tiled 3×3.
fn render_themes(dir: &Path) -> Result<()> {
    let gap = 16u32;
    let (tw, th) = ((W - 2 * gap) / 3, (H - 2 * gap) / 3);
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
                TabView { title: name, claude: None, dot: p.accent, progress: None, exited: false, activity: false },
            ],
            active: 0,
            hover: None,
            panes: vec![PaneView { term: &term, grid: l.grid, lines: l.lines, focused: true, marks: Vec::new() }],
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
            },
            menu: None,
            search: None,
            agents: None,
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
        let (ox, oy) = ((k as u32 % 3) * (tw + gap), (k as u32 / 3) * (th + gap));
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
            ("Split right", "Alt+Shift+=", true),
            ("Split down", "Alt+Shift+-", true),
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

    let agents = AgentsView {
        selected: 0,
        sessions: vec![
            AgentSessionView {
                tab: "~/src/nterm".into(),
                mark: ClaudeMark::Working,
                headline: "Edit crates/nterm/src/app.rs".into(),
                detail: "Opus 5.5 · $0.42 · 37% context · working for 4m12s · “add ctrl+click links and a command palette”".into(),
                subagents: vec![
                    ("Command palette — Reading crates/nterm/src/app.rs".into(), true, "1m48s".into()),
                    ("Link detection".into(), false, "done in 1m03s".into()),
                ],
            },
            AgentSessionView {
                tab: "~/src/api".into(),
                mark: ClaudeMark::NeedsInput,
                headline: "Claude needs your permission to use Bash".into(),
                detail: "Sonnet 5.5 · $0.08 · 12% context · needs input for 0m21s · “migrate the users table”".into(),
                subagents: vec![],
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
        scene.panes = terms.iter().enumerate().map(|(i, (t, grid, lines, focused))| PaneView { term: t, grid: *grid, lines: *lines, focused: *focused, marks: marks(i) }).collect();
        scene.dividers = dividers.iter().map(|d| d.rect).collect();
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
    println!("wrote hero.png, agents.png, palette.png, history.png, panes.png, links.png, themes.png, intro.png, intro-still.png to {}", dir.display());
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
