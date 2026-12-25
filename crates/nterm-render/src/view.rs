//! Layout, hit testing and painting: terminal grid, title bar with tabs and window
//! controls, status bar, and the profile menu.

use std::borrow::Cow;

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor};
use nterm_term::Progress;
use unicode_width::UnicodeWidthChar;

use crate::Instance;
use crate::atlas::{CellMetrics, GlyphCache, GlyphKey};
use crate::palette::{Palette, Rgba, dim, mix};

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
    fn inset(&self, dx: f32, dy: f32) -> Rect {
        Rect { x: self.x + dx, y: self.y + dy, w: (self.w - 2.0 * dx).max(0.0), h: (self.h - 2.0 * dy).max(0.0) }
    }
    fn center(&self, w: f32, h: f32) -> Rect {
        Rect { x: (self.x + (self.w - w) / 2.0).round(), y: (self.y + (self.h - h) / 2.0).round(), w, h }
    }
}

/// What's under the mouse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Tab(usize),
    TabClose(usize),
    NewTab,
    ProfileMenu,
    Minimize,
    Maximize,
    Close,
    /// Empty title bar space: drag to move, double-click to maximize.
    TitleBar,
    Grid,
    Status,
}

/// Where everything goes, in physical pixels.
#[derive(Debug, Clone)]
pub struct Layout {
    pub width: f32,
    pub height: f32,
    pub scale: f32,
    pub cell_w: f32,
    pub cell_h: f32,
    pub tab_bar: Rect,
    pub status: Rect,
    /// The cell grid in pixels, for a single pane filling the window.
    pub grid: Rect,
    /// The space panes are laid out in (the grid before snapping to cells).
    pub content: Rect,
    /// The docked side panel (zero width when it's closed).
    pub side: Rect,
    pub cols: usize,
    pub lines: usize,
}

/// The side panel's header.
struct SideHead {
    /// Each tab, with its label as far as there's room for it.
    tabs: Vec<(Rect, String)>,
    /// Between a tab's edge and its label.
    pad: f32,
    close: Rect,
}

pub struct TitleBarRects {
    pub logo: Rect,
    pub tabs: Vec<Rect>,
    pub new_tab: Rect,
    pub menu: Rect,
    pub minimize: Rect,
    pub maximize: Rect,
    pub close: Rect,
}

impl Layout {
    pub(crate) fn new(width: f32, height: f32, m: &CellMetrics, padding: f32, status_bar: bool, scale: f32, side_cols: usize) -> Self {
        let tab_h = (38.0 * scale).max(m.height * 1.9).round();
        let status_h = if status_bar { (26.0 * scale).max(m.height * 1.5).round() } else { 0.0 };
        // The side panel takes its columns off the right, leaving the terminal at least half.
        let side_w = if side_cols == 0 { 0.0 } else { (side_cols as f32 * m.width + 2.0 * (14.0 * scale).round()).min(width * 0.5).round() };
        let side = Rect { x: width - side_w, y: tab_h, w: side_w, h: (height - tab_h - status_h).max(0.0) };
        let avail_w = (width - side_w - 2.0 * padding).max(m.width);
        let avail_h = (height - tab_h - status_h - 2.0 * padding).max(m.height);
        let cols = (avail_w / m.width).floor().max(2.0) as usize;
        let lines = (avail_h / m.height).floor().max(1.0) as usize;
        Self {
            width,
            height,
            scale,
            cell_w: m.width,
            cell_h: m.height,
            tab_bar: Rect { x: 0.0, y: 0.0, w: width, h: tab_h },
            status: Rect { x: 0.0, y: height - status_h, w: width, h: status_h },
            grid: Rect { x: padding, y: tab_h + padding, w: cols as f32 * m.width, h: lines as f32 * m.height },
            content: Rect { x: padding, y: tab_h + padding, w: avail_w, h: avail_h },
            side,
            cols,
            lines,
        }
    }

    /// How many cells a line of the side panel has.
    pub fn side_cols(&self) -> usize {
        // Rounded down, as `text` does it.
        ((self.side.w - 2.0 * (14.0 * self.scale).round()).max(0.0) / self.cell_w).floor() as usize
    }

    /// How many lines fit in the side panel below its header.
    pub fn side_rows(&self) -> usize {
        let head = (self.cell_h * 2.2).round() + 2.0 * (6.0 * self.scale).round();
        ((self.side.h - head).max(0.0) / self.cell_h).floor() as usize
    }

    /// The status bar's right segments that show, from the right: `spare` ones go while
    /// the left side has less than [`LEFT_CELLS`] for what Claude is doing.
    fn status_right<'a>(&self, status: &'a StatusView) -> Vec<&'a Segment> {
        let s = self.scale;
        let gap = (18.0 * s).round();
        // The margins, the dot and the gap between the sides.
        let keys = status.keys.as_ref().map_or(0.0, |k| (cells(k) as f32 + 2.0 * KEYS_PAD) * self.cell_w + gap);
        let edges = 2.0 * (12.0 * s).round() + (7.0 * s).round() + (8.0 * s).round() + gap + keys;
        let width = |i: &usize| status.right[*i].width(self) + gap;
        let mut shown: Vec<usize> = (0..status.right.len()).collect();
        for spare in &status.spare {
            let left = self.status.w - edges - shown.iter().map(width).sum::<f32>();
            if status.badge.is_none() || left >= LEFT_CELLS * self.cell_w {
                break;
            }
            shown.retain(|i| i != spare);
        }
        shown.iter().rev().map(|&i| &status.right[i]).collect()
    }

    /// The side panel's close button, and the tabs in the room before it. Where that is
    /// short, the gaps between them go first, then half of their padding, and then the
    /// longest labels lose their ends, but not the active tab's.
    fn side_head(&self, view: &SidePanelView) -> SideHead {
        let (r, cw) = (self.side, self.cell_w);
        let pad = (14.0 * self.scale).round();
        let h = (self.cell_h * 2.2).round();
        let close = Rect { x: r.x + r.w - pad - h, y: r.y, w: h, h };
        let mut x = r.x + pad;
        let room = close.x - x;
        let mut sizes: Vec<usize> = view.tabs.iter().map(|t| cells(t)).collect();
        let width = |sizes: &[usize], pad: f32, gap: f32| sizes.iter().map(|n| (*n as f32 + 2.0 * pad) * cw + gap).sum::<f32>() - gap;
        let gap = (4.0 * self.scale).round();
        let spacing = [(1.0, gap), (1.0, 0.0), (0.5, 0.0)];
        let (tab_pad, gap) = spacing.into_iter().find(|&(pad, gap)| width(&sizes, pad, gap) <= room).unwrap_or(spacing[2]);
        while width(&sizes, tab_pad, gap) > room {
            // A letter and the ellipsis say little enough.
            let longest = (0..sizes.len()).filter(|&i| i != view.active && sizes[i] > 2).max_by_key(|&i| sizes[i]);
            let Some(i) = longest else { break };
            sizes[i] -= 1;
        }
        let tabs = view.tabs.iter().zip(sizes).map(|(label, n)| {
            let w = (n as f32 + 2.0 * tab_pad) * cw;
            let tab = Rect { x: x.min(close.x), y: r.y, w: w.min(close.x - x).max(0.0), h };
            x += w + gap;
            (tab, shorten(label, n).into_owned())
        });
        SideHead { tabs: tabs.collect(), pad: tab_pad * cw, close }
    }

    /// The search bar, floating top-right, and below it the history's results.
    fn search_rects(&self) -> (Rect, Rect) {
        let s = self.scale;
        let bar_h = (36.0 * s).max(self.cell_h * 1.7).round();
        let bar_w = (self.cell_w * 56.0).min(self.width - 32.0 * s).round();
        let bar = Rect {
            x: (self.width - bar_w - 16.0 * s).round(),
            y: (self.tab_bar.h + 10.0 * s).round(),
            w: bar_w,
            h: bar_h,
        };
        let results = Rect {
            x: (16.0 * s).round(),
            y: bar.y + bar.h + (10.0 * s).round(),
            w: self.width - (32.0 * s).round(),
            h: (self.status.y - bar.y - bar.h - 22.0 * s).max(self.cell_h * 6.0),
        };
        (bar, results)
    }

    /// Whether the open search is drawn over this point.
    pub fn search_covers(&self, history_mode: bool, x: f32, y: f32) -> bool {
        let (bar, results) = self.search_rects();
        bar.contains(x, y) || (history_mode && results.contains(x, y))
    }

    /// The side panel's rows, laid out top to bottom (after `view.scroll` rows), and
    /// what a click on each part does. Shared by painting and hit-testing.
    pub fn side_panel_items(&self, view: &SidePanelView) -> Vec<(Rect, SideHit)> {
        let s = self.scale;
        let r = self.side;
        let pad = (14.0 * s).round();
        let ch = self.cell_h;
        let cw = self.cell_w;
        let mut out = Vec::new();
        // Header: the tabs and a close button, which nothing may cover.
        let head = self.side_head(view);
        out.push((head.close, SideHit::Close));
        out.extend(head.tabs.iter().enumerate().map(|(i, (tab, _))| (*tab, SideHit::Tab(i))));
        let mut y = r.y + head.close.h + (6.0 * s).round();
        let bottom = r.y + r.h - (6.0 * s).round();
        let inner = r.w - 2.0 * pad;
        for (i, item) in view.items.iter().enumerate().skip(view.scroll) {
            let h = match item {
                SideItem::Section(_) => (ch * 1.9).round(),
                SideItem::Bar { .. } => (ch * 1.5).round(),
                SideItem::Gap => (ch * 0.5).round(),
                SideItem::Buttons(bs) => {
                    // Pills that wrap onto as many rows as they need.
                    let bh = (ch * 1.6).round();
                    let gap = (6.0 * s).round();
                    let (mut bx, mut by) = (r.x + pad, y);
                    for (j, (label, _)) in bs.iter().enumerate() {
                        let w = (label.chars().count() as f32 + 2.0) * cw;
                        if bx + w > r.x + pad + inner && bx > r.x + pad {
                            bx = r.x + pad;
                            by += bh + gap;
                        }
                        if by + bh <= bottom {
                            out.push((Rect { x: bx, y: by, w, h: bh }, SideHit::Button(i, j)));
                        }
                        bx += w + gap;
                    }
                    by + bh + gap - y
                }
                SideItem::Line { .. } => ch,
            };
            if y + h > bottom {
                break;
            }
            if !matches!(item, SideItem::Buttons(_)) {
                out.push((Rect { x: r.x + pad, y, w: inner, h }, SideHit::Row(i)));
            }
            y += h;
        }
        out
    }

    pub fn title_bar(&self, n: usize) -> TitleBarRects {
        let s = self.scale;
        let h = self.tab_bar.h;
        let ctl_w = (46.0 * s).round();
        let close = Rect { x: self.width - ctl_w, y: 0.0, w: ctl_w, h };
        let maximize = Rect { x: close.x - ctl_w, ..close };
        let minimize = Rect { x: maximize.x - ctl_w, ..close };
        let logo = Rect { x: 0.0, y: 0.0, w: (40.0 * s).round(), h };
        let btn = (32.0 * s).round();
        let gap = (2.0 * s).round();

        // Leave room for the buttons and a strip of draggable space.
        let avail = (minimize.x - logo.w - 2.0 * btn - 48.0 * s).max(0.0);
        let max_w = (220.0 * s).round();
        let w = if n == 0 { 0.0 } else { (avail / n as f32).min(max_w).floor() };
        let tabs = (0..n).map(|i| Rect { x: logo.w + i as f32 * w, y: 0.0, w: w - gap, h }).collect();
        let x = logo.w + n as f32 * w;
        let new_tab = Rect { x, y: 0.0, w: btn, h };
        let menu = Rect { x: x + btn, y: 0.0, w: (btn * 0.75).round(), h };
        TitleBarRects { logo, tabs, new_tab, menu, minimize, maximize, close }
    }

    /// The pill a tab is drawn in.
    fn tab_pill(&self, tab: Rect) -> Rect {
        tab.inset(0.0, (7.0 * self.scale).round())
    }

    pub fn tab_close_rect(&self, tab: Rect) -> Rect {
        let pill = self.tab_pill(tab);
        let s = (18.0 * self.scale).round();
        Rect { x: pill.x + pill.w - s - (7.0 * self.scale).round(), y: pill.y + (pill.h - s) / 2.0, w: s, h: s }
    }

    pub fn hit(&self, x: f32, y: f32, tabs: usize) -> Hit {
        if self.tab_bar.contains(x, y) {
            let t = self.title_bar(tabs);
            if t.close.contains(x, y) {
                return Hit::Close;
            }
            if t.maximize.contains(x, y) {
                return Hit::Maximize;
            }
            if t.minimize.contains(x, y) {
                return Hit::Minimize;
            }
            if t.new_tab.contains(x, y) {
                return Hit::NewTab;
            }
            if t.menu.contains(x, y) {
                return Hit::ProfileMenu;
            }
            for (i, r) in t.tabs.iter().enumerate() {
                if r.contains(x, y) {
                    return if self.tab_close_rect(*r).contains(x, y) { Hit::TabClose(i) } else { Hit::Tab(i) };
                }
            }
            return Hit::TitleBar;
        }
        if self.status.h > 0.0 && self.status.contains(x, y) {
            return Hit::Status;
        }
        Hit::Grid
    }

    /// Cell under a pixel position, clamped to the grid; `true` for the right half of the cell.
    /// The whole-cell grid that fits in `r`: its pixel rect, columns and lines.
    pub fn fit(&self, r: Rect) -> (Rect, usize, usize) {
        let cols = (r.w / self.cell_w).floor().max(2.0) as usize;
        let lines = (r.h / self.cell_h).floor().max(1.0) as usize;
        (Rect { x: r.x.round(), y: r.y.round(), w: cols as f32 * self.cell_w, h: lines as f32 * self.cell_h }, cols, lines)
    }

    pub fn cell_at(&self, x: f32, y: f32) -> (usize, usize, bool) {
        let cx = ((x - self.grid.x) / self.cell_w).max(0.0);
        let col = (cx.floor() as usize).min(self.cols.saturating_sub(1));
        let line = (((y - self.grid.y) / self.cell_h).max(0.0).floor() as usize).min(self.lines.saturating_sub(1));
        (col, line, cx.fract() >= 0.5)
    }

    /// Menu panel and its rows.
    /// A right-click menu's frame and rows, opening at (x, y) and kept inside the window.
    /// The theme builder panel, docked right so the terminal stays visible as a live
    /// preview. Theme rows get the space left over (as many of `themes` as fit).
    pub fn theme_builder_rects(&self, themes: usize) -> ThemeBuilderRects {
        let s = self.scale;
        let ch = self.cell_h;
        let margin = (12.0 * s).round();
        let w = (520.0 * s).min(self.content.w * 0.55).round();
        let panel = Rect { x: self.content.x + self.content.w - w - margin, y: self.content.y + margin, w, h: self.content.h - 2.0 * margin };
        let pad = (16.0 * s).round();
        let inner_w = w - 2.0 * pad;
        let x = panel.x + pad;
        let label_h = (ch * 1.5).round();
        let row_h = (ch * 1.55).round();
        let gap = (6.0 * s).round();
        let chip = ((inner_w - 7.0 * gap) / 8.0).floor().min(42.0 * s);
        let slider_h = (ch * 1.7).round();
        let fixed = (ch * 2.2).round() + label_h * 2.0 + 3.0 * (chip + gap) + (ch * 1.6).round() + 3.0 * slider_h + gap + ch * 4.6 + gap + (ch * 2.6).round();
        let fit = (((panel.h - fixed) / row_h).floor().max(3.0) as usize).min(themes).min(12);
        let mut y = panel.y + (ch * 2.2).round();
        let title = Rect { x, y: panel.y, w: inner_w, h: (ch * 2.2).round() };
        y += label_h;
        let theme_label = Rect { x, y: y - label_h, w: inner_w, h: label_h };
        let theme_rows: Vec<Rect> = (0..fit).map(|i| Rect { x, y: y + row_h * i as f32, w: inner_w, h: row_h }).collect();
        y += row_h * fit as f32 + label_h;
        let colors_label = Rect { x, y: y - label_h, w: inner_w, h: label_h };
        let mut chips = Vec::new();
        // Interface colors (6), then the 8 normal and 8 bright ANSI colors.
        for (row, n) in [6usize, 8, 8].into_iter().enumerate() {
            for i in 0..n {
                chips.push(Rect { x: x + (chip + gap) * i as f32, y: y + (chip + gap) * row as f32, w: chip, h: chip });
            }
        }
        y += 3.0 * (chip + gap);
        let info = Rect { x, y, w: inner_w, h: (ch * 1.6).round() };
        y += info.h;
        let sliders = [0, 1, 2].map(|i| Rect { x, y: y + slider_h * i as f32, w: inner_w, h: slider_h });
        y += 3.0 * slider_h + gap;
        let preview = Rect { x, y, w: inner_w, h: (ch * 4.6).round() };
        let footer = Rect { x, y: panel.y + panel.h - (ch * 2.6).round(), w: inner_w, h: (ch * 2.6).round() };
        ThemeBuilderRects { panel, title, theme_label, theme_rows, colors_label, chips, info, sliders, preview, footer }
    }

    pub fn context_menu_rects(&self, x: f32, y: f32, n: usize) -> (Rect, Vec<Rect>) {
        let s = self.scale;
        let row_h = (self.cell_h * 1.75).round();
        let pad = (5.0 * s).round();
        let w = (self.cell_w * 34.0).max(220.0 * s).round();
        let h = row_h * n as f32 + 2.0 * pad;
        let x = x.min(self.width - w - 4.0 * s).max(4.0 * s).round();
        let y = if y + h > self.height - 4.0 * s { (y - h).max(4.0 * s) } else { y }.round();
        let rows = (0..n).map(|i| Rect { x: x + pad, y: y + pad + row_h * i as f32, w: w - 2.0 * pad, h: row_h }).collect();
        (Rect { x, y, w, h }, rows)
    }

    pub fn menu_rects(&self, n: usize) -> (Rect, Vec<Rect>) {
        let s = self.scale;
        let row_h = (34.0 * s).max(self.cell_h * 1.6).round();
        let header = (40.0 * s).round();
        let pad = (6.0 * s).round();
        let w = (self.cell_w * 40.0).max(320.0 * s).min(self.width - 40.0 * s).round();
        let h = header + row_h * n as f32 + pad;
        let x = ((self.width - w) / 2.0).round();
        let y = (self.tab_bar.h + 48.0 * s).round();
        let rows = (0..n)
            .map(|i| Rect { x: x + pad, y: y + header + row_h * i as f32, w: w - 2.0 * pad, h: row_h })
            .collect();
        (Rect { x, y, w, h }, rows)
    }
}

/// Claude Code's state in a tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeMark {
    Working,
    NeedsInput,
    /// The turn is over, but work it started still runs and wakes Claude up.
    Background,
    /// A turn ended and you haven't looked yet.
    Done,
    /// The same, but it ended with an error.
    Failed,
    Idle,
}

pub const CLAUDE_COLOR: Rgba = [0.851, 0.467, 0.341, 1.0];

pub struct TabView<'a> {
    pub title: &'a str,
    /// Set while Claude Code runs in the tab; replaces the profile dot.
    pub claude: Option<ClaudeMark>,
    /// Color identifying the profile kind (PowerShell, WSL, ...).
    pub dot: Rgba,
    pub progress: Option<Progress>,
    pub exited: bool,
    /// Output arrived while the tab was in the background.
    pub activity: bool,
    /// A color you gave the tab: it tints the tab and replaces the profile dot.
    pub color: Option<Rgba>,
}

pub enum Segment {
    Text { text: String, warn: bool },
    /// Text in its own color, e.g. a branch with CI state.
    Badge { text: String, color: Rgba },
    /// A labelled mini bar, `value` in 0–1.
    Meter { label: String, value: f32, text: String },
}

/// How many cells the left side of the status bar gets, if need be, when it has a badge.
const LEFT_CELLS: f32 = 40.0;
/// Cells on either side of the text on the key combination's cap.
const KEYS_PAD: f32 = 0.75;

impl Segment {
    /// How wide it is in the status bar.
    fn width(&self, layout: &Layout) -> f32 {
        let text = |t: &str| cells(t) as f32 * layout.cell_w;
        match self {
            Segment::Text { text: t, .. } | Segment::Badge { text: t, .. } => text(t),
            Segment::Meter { label, text: t, .. } => text(label) + text(t) + (36.0 * layout.scale).round() + 2.0 * (6.0 * layout.scale).round(),
        }
    }
}

#[derive(Default)]
pub struct StatusView {
    pub dot: Option<Rgba>,
    /// Shown right after the dot, e.g. Claude's state.
    pub badge: Option<(String, Rgba)>,
    pub left: String,
    pub progress: Option<Progress>,
    pub right: Vec<Segment>,
    /// Indexes into `right` of what may go when there's no room for the badge, the
    /// least useful first.
    pub spare: Vec<usize>,
    /// The key combination just pressed, left of `right`.
    pub keys: Option<String>,
}

/// One Claude Code session in the agents panel.
pub struct AgentSessionView {
    pub tab: String,
    pub mark: ClaudeMark,
    pub headline: String,
    pub detail: String,
    /// Subagents: (label, running, elapsed or finished text).
    pub subagents: Vec<(String, bool, String)>,
}

pub struct AgentsView {
    pub sessions: Vec<AgentSessionView>,
    pub selected: usize,
}

pub struct MenuView<'a> {
    pub title: &'a str,
    pub items: Vec<(String, Rgba)>,
    pub selected: usize,
}

/// A history search result, preformatted for display.
pub struct HistoryRow {
    pub when: String,
    pub profile: String,
    pub text: String,
}

pub struct SearchView<'a> {
    pub query: &'a str,
    /// Searching the on-disk history instead of the scrollback.
    pub history_mode: bool,
    /// "3 of 17", "no matches", "searching…".
    pub status: String,
    /// Visible scrollback matches, in grid coordinates (inclusive).
    pub matches: Vec<(Point, Point)>,
    pub current: Option<(Point, Point)>,
    pub results: Vec<HistoryRow>,
    pub selected: usize,
    /// Lines around the selected result: (time, text, is the hit).
    pub context: Vec<(String, String, bool)>,
}

/// One row of the command palette.
pub struct CommandItem {
    pub label: String,
    /// Right-aligned, e.g. the keyboard shortcut.
    pub hint: String,
    pub dot: Option<Rgba>,
    /// Char indices of `label` that matched the query.
    pub matched: Vec<usize>,
}

pub struct CommandsView<'a> {
    pub query: &'a str,
    /// Shown while the query is empty.
    pub placeholder: &'a str,
    pub items: Vec<CommandItem>,
    pub selected: usize,
}

/// How the cursor is drawn this frame.
#[derive(Debug, Clone, Copy)]
pub struct CursorView {
    /// The terminal wants a cursor (DECTCEM) and the view isn't scrolled away from it.
    pub visible: bool,
    /// Blink phase, 0..=1.
    pub alpha: f32,
    /// Animated position in (column, line) cells, while gliding to the real one.
    pub glide: Option<(f32, f32)>,
}

impl Default for CursorView {
    fn default() -> Self {
        Self { visible: true, alpha: 1.0, glide: None }
    }
}

/// One terminal in the active tab.
pub struct PaneView<'a, T: EventListener> {
    pub term: &'a Term<T>,
    /// Where its cells go, from [`Layout::fit`].
    pub grid: Rect,
    pub lines: usize,
    /// Has the keyboard (the cursor, link and search belong to this one).
    pub focused: bool,
    /// Finished commands' prompts on screen: (screen line, exit code), drawn in the
    /// gutter left of the text.
    pub marks: Vec<(usize, i32)>,
    /// Quick select labels.
    pub hints: Vec<HintView>,
    /// Copy mode's cursor: (screen line, column).
    pub copy_cursor: Option<(usize, usize)>,
    /// The command whose output is on screen, while its prompt is scrolled away.
    pub header: Option<HeaderView>,
    pub scrollbar: Option<ScrollbarView>,
    /// Typing goes to every pane in the tab.
    pub broadcast: bool,
    /// The visual bell, fading from 1 to 0.
    pub flash: f32,
    /// Cells showing a secret: (screen line, column), drawn as dots.
    pub masked: Vec<(usize, usize)>,
}

/// A quick select target: screen (line, column) of its first and last cells.
#[derive(Debug, Clone)]
pub struct HintView {
    pub start: (usize, usize),
    pub end: (usize, usize),
    pub label: String,
    /// How many of the label's letters have been typed.
    pub typed: usize,
}

#[derive(Debug, Clone)]
pub struct HeaderView {
    pub command: String,
    /// "✗ 101 · 12.3s"
    pub detail: String,
    pub failed: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ScrollbarView {
    pub track: Rect,
    /// The visible part, as fractions of the whole: top and height.
    pub thumb: (f32, f32),
    /// Prompts and search hits: position (0–1) and color.
    pub marks: Vec<(f32, Rgba)>,
    pub alpha: f32,
}

impl ScrollbarView {
    /// The scrollbar's thumb, in pixels.
    pub fn thumb_rect(&self) -> Rect {
        let min = self.track.w * 3.0;
        let h = (self.track.h * self.thumb.1).max(min).min(self.track.h);
        let y = self.track.y + (self.track.h - h) * (self.thumb.0 / (1.0 - self.thumb.1).max(1e-6)).clamp(0.0, 1.0);
        Rect { y, h, ..self.track }
    }
}

/// One row of the side panel.
#[derive(Debug, Clone)]
pub enum SideItem {
    /// A small heading.
    Section(String),
    /// A line of colored spans: (text, color, bold). `indent` is in cells.
    Line { spans: Vec<(String, Rgba, bool)>, indent: u8, clickable: bool },
    /// A labelled meter: value 0–1.
    Bar { label: String, value: f32, text: String, color: Rgba },
    /// A row of buttons: (label, enabled).
    Buttons(Vec<(String, bool)>),
    Gap,
}

/// What a click in the side panel hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideHit {
    Tab(usize),
    Close,
    /// An item, by index into [`SidePanelView::items`].
    Row(usize),
    /// A button: (item index, button index).
    Button(usize, usize),
}

/// The docked side panel: agents and usage, or git.
#[derive(Debug, Clone, Default)]
pub struct SidePanelView {
    pub tabs: Vec<String>,
    pub active: usize,
    pub items: Vec<SideItem>,
    /// Items scrolled past.
    pub scroll: usize,
    pub hover: Option<SideHit>,
}

/// Where the theme builder's parts go (see [`Layout::theme_builder_rects`]).
#[derive(Debug, Clone)]
pub struct ThemeBuilderRects {
    pub panel: Rect,
    pub title: Rect,
    pub theme_label: Rect,
    /// The visible theme rows.
    pub theme_rows: Vec<Rect>,
    pub colors_label: Rect,
    /// 22 color chips: 6 interface colors, 8 ANSI, 8 bright ANSI.
    pub chips: Vec<Rect>,
    pub info: Rect,
    /// Hue, saturation, lightness.
    pub sliders: [Rect; 3],
    pub preview: Rect,
    pub footer: Rect,
}

/// A theme in the builder's list.
#[derive(Debug, Clone)]
pub struct ThemeCard {
    pub name: String,
    /// Background, foreground, accent, then a few ANSI colors.
    pub swatch: Vec<Rgba>,
    /// The theme the config uses.
    pub current: bool,
    pub custom: bool,
}

/// The visual theme builder and switcher.
#[derive(Debug, Clone)]
pub struct ThemeBuilderView {
    /// What's being edited, and whether it differs from what was loaded.
    pub name: String,
    pub dirty: bool,
    /// The visible rows of the theme list, and which of them is selected.
    pub themes: Vec<ThemeCard>,
    pub selected_theme: Option<usize>,
    /// 0: themes list, 1: color chips, 2: sliders.
    pub focus: u8,
    /// The 22 colors being edited.
    pub chips: Vec<Rgba>,
    pub selected_chip: usize,
    pub chip_label: String,
    pub chip_hex: String,
    /// Which slider has the keyboard.
    pub channel: usize,
    /// Hue, saturation, lightness, 0–1.
    pub values: [f32; 3],
    pub value_text: [String; 3],
    /// Colors along each slider.
    pub stops: [Vec<Rgba>; 3],
    /// A line being typed: (label, text), for a hex color or the name to save as.
    pub input: Option<(String, String)>,
    pub hints: String,
}

/// A hover preview: where a link goes, near the mouse.
pub struct TooltipView {
    /// The hovered text's cell box, which the tooltip sits just above (or below).
    pub anchor: Rect,
    /// A headline above the text (a GitHub PR's title, say), drawn bold.
    pub title: Option<String>,
    pub text: String,
    pub hint: String,
}

/// A right-click menu at a point.
pub struct ContextMenuView {
    pub x: f32,
    pub y: f32,
    /// Label, shortcut hint, and whether it can be picked.
    pub items: Vec<(String, String, bool)>,
    pub selected: Option<usize>,
}

pub struct Ui<'a, T: EventListener> {
    pub tabs: Vec<TabView<'a>>,
    pub active: usize,
    pub hover: Option<Hit>,
    pub panes: Vec<PaneView<'a, T>>,
    /// Gaps between split panes; a line is drawn down the middle of each.
    pub dividers: Vec<Rect>,
    pub cursor: CursorView,
    /// A hyperlink under the mouse (Ctrl held), in grid coordinates, inclusive.
    pub link: Option<(Point, Point)>,
    pub commands: Option<CommandsView<'a>>,
    /// Seconds into the startup intro, while it plays.
    pub intro: Option<f32>,
    /// A short message and its opacity.
    pub toast: Option<(&'a str, f32)>,
    pub status: StatusView,
    pub menu: Option<MenuView<'a>>,
    pub search: Option<SearchView<'a>>,
    pub agents: Option<AgentsView>,
    pub theme_builder: Option<ThemeBuilderView>,
    pub side_panel: Option<SidePanelView>,
    pub tooltip: Option<TooltipView>,
    pub context_menu: Option<ContextMenuView>,
    pub maximized: bool,
    pub focused: bool,
    /// Seconds since start, for animations.
    pub time: f32,
}

impl<T: EventListener> Ui<'_, T> {
    pub fn background(&self, palette: &Palette) -> Rgba {
        match self.panes.iter().find(|p| p.focused).or(self.panes.first()) {
            Some(p) => palette.resolve(Color::Named(NamedColor::Background), p.term.colors()),
            None => palette.background,
        }
    }
}

/// Instances in draw order.
#[derive(Default)]
pub(crate) struct Layers {
    pub grid_bg: Vec<Instance>,
    pub grid_fg: Vec<Instance>,
    pub chrome_bg: Vec<Instance>,
    pub chrome_fg: Vec<Instance>,
    pub overlay_bg: Vec<Instance>,
    pub overlay_fg: Vec<Instance>,
}

impl Layers {
    pub fn flatten_into(self, out: &mut Vec<Instance>) {
        for layer in [self.grid_bg, self.grid_fg, self.chrome_bg, self.chrome_fg, self.overlay_bg, self.overlay_fg] {
            out.extend(layer);
        }
    }
}

pub(crate) fn rect(out: &mut Vec<Instance>, r: Rect, color: Rgba) {
    out.push(Instance {
        pos: [r.x.round(), r.y.round()],
        size: [r.w.round(), r.h.round()],
        uv: GlyphCache::white_uv(),
        color,
        mode: 0.0,
    });
}

pub(crate) fn rrect(out: &mut Vec<Instance>, r: Rect, color: Rgba, radius: f32) {
    out.push(Instance {
        pos: [r.x.round(), r.y.round()],
        size: [r.w.round(), r.h.round()],
        uv: GlyphCache::white_uv(),
        color,
        mode: 2.0 + radius.max(0.0),
    });
}

/// A soft glow filling `r`, fading out over `soft` pixels at its edges.
pub(crate) fn glow(out: &mut Vec<Instance>, r: Rect, color: Rgba, soft: f32) {
    out.push(Instance {
        pos: [r.x.round(), r.y.round()],
        size: [r.w.round(), r.h.round()],
        uv: GlyphCache::white_uv(),
        color,
        mode: 10000.0 + soft.max(1.0),
    });
}

/// An "×" filling `r`.
fn cross(out: &mut Vec<Instance>, r: Rect, color: Rgba, stroke: f32) {
    out.push(Instance {
        pos: [r.x.round(), r.y.round()],
        size: [r.w.round(), r.h.round()],
        uv: GlyphCache::white_uv(),
        color,
        mode: -1.0 - stroke,
    });
}

pub(crate) fn with_alpha(c: Rgba, a: f32) -> Rgba {
    [c[0], c[1], c[2], c[3] * a]
}

/// Draw one character with its cell's top-left at (x, y).
pub(crate) fn glyph(out: &mut Vec<Instance>, cache: &mut GlyphCache, x: f32, y: f32, key: GlyphKey, color: Rgba) {
    if let Some(g) = cache.get(key) {
        out.push(Instance {
            pos: [(x + g.offset[0]).round(), (y + g.offset[1]).round()],
            size: g.size,
            uv: g.uv,
            color,
            mode: if g.colored { 1.0 } else { 0.0 },
        });
    }
}

/// How many cells a character takes, here and in the grid: two if it's a wide one
/// (Chinese, Japanese, Korean, most emoji).
pub fn char_cells(c: char) -> usize {
    c.width().unwrap_or(1).max(1)
}

/// How many cells `s` takes.
pub fn cells(s: &str) -> usize {
    s.chars().map(char_cells).sum()
}

/// The start of `s` that fits in `max` cells.
pub fn fit_cells(s: &str, max: usize) -> &str {
    let mut used = 0;
    let end = s.char_indices().find(|(_, c)| {
        used += char_cells(*c);
        used > max
    });
    &s[..end.map_or(s.len(), |(i, _)| i)]
}

/// `s` cut to `max` cells, with an ellipsis if there's more.
pub fn shorten(s: &str, max: usize) -> Cow<'_, str> {
    if max == 0 || cells(s) <= max {
        return fit_cells(s, max).into();
    }
    format!("{}…", fit_cells(s, max - 1)).into()
}

/// Monospace text, truncated with an ellipsis to fit `max_w`. Returns the width drawn.
#[allow(clippy::too_many_arguments)]
pub(crate) fn text(out: &mut Vec<Instance>, cache: &mut GlyphCache, x: f32, y: f32, s: &str, color: Rgba, bold: bool, max_w: f32) -> f32 {
    let cw = cache.metrics.width;
    let mut cx = x;
    for c in shorten(s, (max_w / cw).floor().max(0.0) as usize).chars() {
        glyph(out, cache, cx, y, GlyphKey { c, bold, italic: false }, color);
        cx += char_cells(c) as f32 * cw;
    }
    cx - x
}

pub(crate) fn text_width(cache: &GlyphCache, s: &str) -> f32 {
    cells(s) as f32 * cache.metrics.width
}

/// Top y that vertically centers a line of text in `r`.
/// The Block Elements (U+2580–U+259F) as parts of the cell: (x, y, w, h) in cell
/// fractions, and coverage (the shades ░▒▓ are translucent fills).
type BlockParts = Vec<(f32, f32, f32, f32, f32)>;

fn block_element(c: char) -> Option<BlockParts> {
    let u = c as u32;
    if !(0x2580..=0x259F).contains(&u) {
        return None;
    }
    let e = 1.0 / 8.0;
    let (ul, ur, ll, lr) = ((0.0, 0.0, 0.5, 0.5, 1.0), (0.5, 0.0, 0.5, 0.5, 1.0), (0.0, 0.5, 0.5, 0.5, 1.0), (0.5, 0.5, 0.5, 0.5, 1.0));
    Some(match u {
        0x2580 => vec![(0.0, 0.0, 1.0, 0.5, 1.0)],
        // ▁▂▃▄▅▆▇█: lower n eighths.
        0x2581..=0x2588 => {
            let n = (u - 0x2580) as f32;
            vec![(0.0, 1.0 - n * e, 1.0, n * e, 1.0)]
        }
        // ▉▊▋▌▍▎▏: left 7..1 eighths.
        0x2589..=0x258F => {
            let n = (0x2590 - u) as f32;
            vec![(0.0, 0.0, n * e, 1.0, 1.0)]
        }
        0x2590 => vec![(0.5, 0.0, 0.5, 1.0, 1.0)],
        0x2591 => vec![(0.0, 0.0, 1.0, 1.0, 0.25)],
        0x2592 => vec![(0.0, 0.0, 1.0, 1.0, 0.5)],
        0x2593 => vec![(0.0, 0.0, 1.0, 1.0, 0.75)],
        0x2594 => vec![(0.0, 0.0, 1.0, e, 1.0)],
        0x2595 => vec![(1.0 - e, 0.0, e, 1.0, 1.0)],
        0x2596 => vec![ll],
        0x2597 => vec![lr],
        0x2598 => vec![ul],
        0x2599 => vec![ul, ll, lr],
        0x259A => vec![ul, lr],
        0x259B => vec![ul, ur, ll],
        0x259C => vec![ul, ur, lr],
        0x259D => vec![ur],
        0x259E => vec![ur, ll],
        _ => vec![ur, ll, lr],
    })
}

fn text_y(r: Rect, cell_h: f32) -> f32 {
    (r.y + (r.h - cell_h) / 2.0).round()
}

pub(crate) fn paint<T: EventListener>(layers: &mut Layers, cache: &mut GlyphCache, palette: &Palette, layout: &Layout, ui: &Ui<'_, T>) {
    let split = ui.panes.len() > 1;
    for pane in &ui.panes {
        let (cursor, link, search) = if pane.focused {
            (ui.cursor, ui.link, ui.search.as_ref())
        } else {
            (CursorView { glide: None, alpha: 1.0, ..ui.cursor }, None, None)
        };
        let area = GridArea { origin: pane.grid, lines: pane.lines };
        paint_grid::<_, true>(layers, cache, palette, layout, area, pane.term, cursor, ui.focused && pane.focused, link, search);
        // A slim green or red bar beside each finished command's prompt.
        let s = layout.scale;
        let w = (2.0 * s).round().max(2.0);
        for &(line, code) in &pane.marks {
            let color = if code == 0 { with_alpha(palette.colors[2], 0.75) } else { palette.colors[1] };
            let y = pane.grid.y + line as f32 * layout.cell_h;
            let r = Rect { x: (pane.grid.x - (6.0 * s).round()).max(0.0), y: (y + layout.cell_h * 0.15).round(), w, h: (layout.cell_h * 0.7).round() };
            rrect(&mut layers.chrome_bg, r, color, w / 2.0);
        }
        // The panes you aren't typing in recede a little.
        if split && !pane.focused {
            let bg = palette.resolve(Color::Named(NamedColor::Background), pane.term.colors());
            rect(&mut layers.chrome_bg, pane.grid, with_alpha(bg, 0.32));
        }
        paint_pane_extras(layers, cache, palette, layout, pane);
    }
    let line = layout.scale.round().max(1.0);
    for d in &ui.dividers {
        let r = if d.w < d.h {
            Rect { x: (d.x + d.w / 2.0 - line / 2.0).round(), w: line, ..*d }
        } else {
            Rect { y: (d.y + d.h / 2.0 - line / 2.0).round(), h: line, ..*d }
        };
        rect(&mut layers.chrome_bg, r, mix(palette.background, palette.foreground, 0.16));
    }
    paint_title_bar(layers, cache, palette, layout, ui);
    if let Some(side) = &ui.side_panel {
        paint_side_panel(layers, cache, palette, layout, side);
    }
    if layout.status.h > 0.0 {
        paint_status(layers, cache, palette, layout, &ui.status, ui.time);
    }
    if let Some(search) = &ui.search {
        paint_search(layers, cache, palette, layout, search, ui.time);
    }
    if let Some(menu) = &ui.menu {
        paint_menu(layers, cache, palette, layout, menu);
    }
    if let Some(agents) = &ui.agents {
        paint_agents(layers, cache, palette, layout, agents, ui.time);
    }
    if let Some(tb) = &ui.theme_builder {
        paint_theme_builder(layers, cache, palette, layout, tb, ui.time);
    }
    if let Some(commands) = &ui.commands {
        paint_commands(layers, cache, palette, layout, commands, ui.time);
    }
    if let Some(tip) = &ui.tooltip {
        paint_tooltip(layers, cache, palette, layout, tip);
    }
    if let Some(menu) = &ui.context_menu {
        paint_context_menu(layers, cache, palette, layout, menu);
    }
    if let Some((msg, alpha)) = ui.toast {
        paint_toast(layers, cache, palette, layout, msg, alpha);
    }
    if let Some(t) = ui.intro {
        crate::intro::paint_intro(layers, cache, palette, layout, t);
    }
}

/// Where a pane's cells are drawn.
#[derive(Clone, Copy)]
struct GridArea {
    origin: Rect,
    lines: usize,
}

/// A cell nothing was ever printed in: a space on the default background, with no
/// underline, inverse or other attribute that would show.
fn untouched_blank(cell: &Cell) -> bool {
    cell.c == ' ' && cell.flags.is_empty() && cell.bg == Color::Named(NamedColor::Background)
}

/// Draw a pane's cells and cursor. `SKIP_BLANKS` passes over cells that draw nothing,
/// which is most of a typical screen; the tests turn it off to compare.
#[allow(clippy::too_many_arguments)]
fn paint_grid<T: EventListener, const SKIP_BLANKS: bool>(
    layers: &mut Layers,
    cache: &mut GlyphCache,
    palette: &Palette,
    layout: &Layout,
    area: GridArea,
    term: &Term<T>,
    cursor_view: CursorView,
    focused: bool,
    link: Option<(Point, Point)>,
    search: Option<&SearchView<'_>>,
) {
    let content = term.renderable_content();
    let match_bg = mix(palette.background, palette.colors[3], 0.35);
    let in_match = |p: Point| -> Option<bool> {
        let s = search.filter(|s| !s.history_mode)?;
        if s.current.is_some_and(|(a, b)| p >= a && p <= b) {
            return Some(true);
        }
        s.matches.iter().any(|&(a, b)| p >= a && p <= b).then_some(false)
    };
    let colors = content.colors;
    let offset = content.display_offset as i32;
    let default_bg = palette.resolve(Color::Named(NamedColor::Background), colors);
    let cursor_color = colors[NamedColor::Cursor as usize]
        .map(|c| [c.r as f32 / 255.0, c.g as f32 / 255.0, c.b as f32 / 255.0, 1.0])
        .unwrap_or(palette.cursor);
    let (cw, ch) = (layout.cell_w, layout.cell_h);
    let baseline = cache.metrics.baseline;

    let cursor = content.cursor;
    let cursor_line = cursor.point.line.0 + offset;
    let cursor_col = cursor.point.column.0;
    let cursor_visible = cursor_view.visible && cursor.shape != CursorShape::Hidden;
    // An unfocused window shows a hollow block.
    let shape = if !focused && cursor.shape == CursorShape::Block { CursorShape::HollowBlock } else { cursor.shape };
    let gliding = cursor_view.glide.filter(|&(gx, gy)| (gx - cursor_col as f32).abs() + (gy - cursor_line as f32).abs() > 0.02);
    // The block inverts its cell only while at rest and fully lit.
    let block_cursor = cursor_visible && shape == CursorShape::Block && gliding.is_none() && cursor_view.alpha > 0.5;

    // A selection, a match, a hovered link or the cursor can show on a blank too.
    let skip_blanks = SKIP_BLANKS && content.selection.is_none() && link.is_none() && search.is_none();

    for indexed in content.display_iter {
        let line = indexed.point.line.0 + offset;
        if skip_blanks && untouched_blank(indexed.cell) && !(line == cursor_line && indexed.point.column.0 == cursor_col) {
            continue;
        }
        if line < 0 || line as usize >= area.lines {
            continue;
        }
        let col = indexed.point.column.0;
        let cell = indexed.cell;
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            continue;
        }
        let x = area.origin.x + col as f32 * cw;
        let y = area.origin.y + line as f32 * ch;
        let width = if cell.flags.contains(Flags::WIDE_CHAR) { 2.0 } else { 1.0 };

        let mut fg = palette.resolve(cell.fg, colors);
        let mut bg = palette.resolve(cell.bg, colors);
        if cell.flags.contains(Flags::DIM) {
            fg = dim(fg);
        }
        if cell.flags.contains(Flags::INVERSE) {
            std::mem::swap(&mut fg, &mut bg);
        }
        if content.selection.is_some_and(|s| s.contains(indexed.point)) {
            bg = palette.selection;
        }
        match in_match(indexed.point) {
            Some(true) => {
                bg = palette.colors[3];
                fg = palette.background;
            }
            Some(false) => bg = match_bg,
            None => {}
        }
        let in_link = link.is_some_and(|(a, b)| indexed.point >= a && indexed.point <= b);
        if in_link {
            fg = palette.accent;
        }
        if block_cursor && line == cursor_line && col == cursor_col {
            fg = bg;
            bg = cursor_color;
        }

        if bg != default_bg {
            rect(&mut layers.grid_bg, Rect { x, y, w: cw * width, h: ch }, bg);
        }
        if cell.flags.contains(Flags::HIDDEN) {
            continue;
        }
        // Block elements (bars, shades, quadrants) are drawn, not taken from a font:
        // fonts disagree on their size and baseline, and fallback fonts misplace them.
        if let Some(parts) = block_element(cell.c) {
            let snap = |v: f32| v.round();
            for (fx, fy, fw, fh, a) in parts {
                let (x0, x1) = (snap(x + fx * cw), snap(x + (fx + fw) * cw));
                let (y0, y1) = (snap(y + fy * ch), snap(y + (fy + fh) * ch));
                rect(&mut layers.grid_fg, Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }, with_alpha(fg, fg[3] * a));
            }
        } else {
            let key = GlyphKey { c: cell.c, bold: cell.flags.contains(Flags::BOLD), italic: cell.flags.contains(Flags::ITALIC) };
            glyph(&mut layers.grid_fg, cache, x, y, key, fg);
        }

        let thick = (ch / 16.0).round().max(1.0);
        if in_link || cell.flags.intersects(Flags::ALL_UNDERLINES) {
            let uy = (y + baseline + thick * 1.5).min(y + ch - thick);
            rect(&mut layers.grid_fg, Rect { x, y: uy, w: cw * width, h: thick }, fg);
            if cell.flags.contains(Flags::DOUBLE_UNDERLINE) {
                rect(&mut layers.grid_fg, Rect { x, y: uy - thick * 2.0, w: cw * width, h: thick }, fg);
            }
        }
        if cell.flags.contains(Flags::STRIKEOUT) {
            let sy = y + (baseline * 0.65).round();
            rect(&mut layers.grid_fg, Rect { x, y: sy, w: cw * width, h: thick }, fg);
        }
    }

    if cursor_visible && cursor_line >= 0 && (cursor_line as usize) < area.lines {
        let (gx, gy) = gliding.unwrap_or((cursor_col as f32, cursor_line as f32));
        let x = area.origin.x + gx * cw;
        let y = area.origin.y + gy * ch;
        let t = (cw / 8.0).round().max(2.0);
        let cursor_color = with_alpha(cursor_color, cursor_view.alpha);
        if shape == CursorShape::Block && !block_cursor {
            // Moving or fading: a translucent block behind the text.
            rrect(&mut layers.grid_bg, Rect { x, y, w: cw, h: ch }, with_alpha(cursor_color, 0.85), (cw * 0.12).round());
        }
        match shape {
            CursorShape::Beam => rect(&mut layers.grid_fg, Rect { x, y, w: t, h: ch }, cursor_color),
            CursorShape::Underline => rect(&mut layers.grid_fg, Rect { x, y: y + ch - t, w: cw, h: t }, cursor_color),
            CursorShape::HollowBlock => {
                for r in [
                    Rect { x, y, w: cw, h: 1.0 },
                    Rect { x, y: y + ch - 1.0, w: cw, h: 1.0 },
                    Rect { x, y, w: 1.0, h: ch },
                    Rect { x: x + cw - 1.0, y, w: 1.0, h: ch },
                ] {
                    rect(&mut layers.grid_fg, r, cursor_color);
                }
            }
            CursorShape::Block | CursorShape::Hidden => {}
        }
    }
}

fn progress_color(p: Progress, palette: &Palette) -> Rgba {
    match p {
        Progress::Error(_) => palette.colors[1],
        Progress::Paused(_) => palette.colors[3],
        _ => palette.accent,
    }
}

/// A rounded progress bar inside `r`; indeterminate progress sweeps across.
fn progress_bar(out: &mut Vec<Instance>, r: Rect, p: Progress, palette: &Palette, time: f32) {
    let color = progress_color(p, palette);
    let radius = r.h / 2.0;
    match p {
        Progress::Normal(v) | Progress::Error(v) | Progress::Paused(v) => {
            let w = (r.w * v as f32 / 100.0).max(if v > 0 { r.h } else { 0.0 });
            rrect(out, Rect { w, ..r }, color, radius);
        }
        Progress::Indeterminate => {
            let chunk = r.w * 0.3;
            let t = (time * 0.7).fract();
            let x = r.x + (r.w + chunk) * t - chunk;
            let x0 = x.max(r.x);
            let x1 = (x + chunk).min(r.x + r.w);
            if x1 > x0 {
                rrect(out, Rect { x: x0, w: x1 - x0, ..r }, color, radius);
            }
        }
    }
}

fn paint_title_bar<T: EventListener>(layers: &mut Layers, cache: &mut GlyphCache, palette: &Palette, layout: &Layout, ui: &Ui<'_, T>) {
    let s = layout.scale;
    let bar = layout.tab_bar;
    let fg = palette.foreground;
    let chrome = palette.chrome;
    let ch = layout.cell_h;
    let hover = ui.hover;
    // Everything in the title bar fades a little when the window loses focus.
    let focus = if ui.focused { 1.0 } else { 0.6 };
    let muted = with_alpha(mix(chrome, fg, 0.55), focus);
    let bright = with_alpha(fg, focus);

    rect(&mut layers.chrome_bg, bar, chrome);
    let t = layout.title_bar(ui.tabs.len());

    // Logo: a prompt chevron in the accent color.
    glyph(
        &mut layers.chrome_fg,
        cache,
        t.logo.x + ((t.logo.w - layout.cell_w) / 2.0).round(),
        text_y(t.logo, ch),
        GlyphKey { c: '❯', bold: true, italic: false },
        with_alpha(palette.accent, focus),
    );

    for (i, (tab, r)) in ui.tabs.iter().zip(&t.tabs).enumerate() {
        let active = i == ui.active;
        let hovered = matches!(hover, Some(Hit::Tab(j)) | Some(Hit::TabClose(j)) if j == i);
        let pill = layout.tab_pill(*r);
        let radius = (8.0 * s).round();
        match tab.color {
            Some(c) => rrect(&mut layers.chrome_bg, pill, mix(chrome, c, if active { 0.30 } else if hovered { 0.20 } else { 0.13 }), radius),
            None if active => rrect(&mut layers.chrome_bg, pill, mix(chrome, fg, 0.10), radius),
            None if hovered => rrect(&mut layers.chrome_bg, pill, mix(chrome, fg, 0.05), radius),
            None => {}
        }
        if let (Some(c), true) = (tab.color, active) {
            let h = (2.0 * s).round().max(2.0);
            rrect(&mut layers.chrome_fg, Rect { x: pill.x + radius, y: pill.y + pill.h - h, w: pill.w - 2.0 * radius, h }, c, h / 2.0);
        }

        let pad = (12.0 * s).round();
        let ty = text_y(pill, ch);
        let mut x = pill.x + pad;

        // Profile dot; it becomes a ring for background activity and red when the shell failed.
        let d = (8.0 * s).round();
        let dot = Rect { x, y: (pill.y + (pill.h - d) / 2.0).round(), w: d, h: d };
        if let Some(mark) = tab.claude {
            claude_mark(&mut layers.chrome_fg, &mut layers.chrome_bg, cache, x, ty, layout.cell_w, mark, palette, ui.time, focus);
            x += layout.cell_w + (6.0 * s).round();
        } else {
            let dot_color = if tab.exited { palette.colors[1] } else { tab.color.unwrap_or(tab.dot) };
            rrect(&mut layers.chrome_fg, dot, with_alpha(dot_color, if active || tab.activity { focus } else { 0.55 * focus }), d);
            if tab.activity {
                rrect(&mut layers.chrome_bg, dot.inset(-3.0 * s, -3.0 * s), with_alpha(dot_color, 0.25), d);
            }
            x += d + (8.0 * s).round();
        }

        let close = layout.tab_close_rect(*r);
        let title_w = close.x - x - (4.0 * s).round();
        text(&mut layers.chrome_fg, cache, x, ty, tab.title, if active { bright } else { muted }, false, title_w);

        if active || hovered {
            if hover == Some(Hit::TabClose(i)) {
                rrect(&mut layers.chrome_bg, close, mix(chrome, fg, 0.16), (4.0 * s).round());
            }
            cross(&mut layers.chrome_fg, close.center((8.0 * s).round(), (8.0 * s).round()), muted, 1.2 * s);
        }

        if let Some(p) = tab.progress {
            let h = (3.0 * s).round().max(2.0);
            let track = Rect { x: pill.x + pad, y: pill.y + pill.h - h - (3.0 * s).round(), w: pill.w - 2.0 * pad, h };
            rrect(&mut layers.chrome_bg, track, mix(chrome, fg, 0.12), h);
            progress_bar(&mut layers.chrome_fg, track, p, palette, ui.time);
        }
    }

    // New tab and profile menu buttons.
    for (r, which) in [(t.new_tab, Hit::NewTab), (t.menu, Hit::ProfileMenu)] {
        if hover == Some(which) {
            rrect(&mut layers.chrome_bg, r.inset((3.0 * s).round(), (8.0 * s).round()), mix(chrome, fg, 0.08), (6.0 * s).round());
        }
    }
    let plus = t.new_tab.center((10.0 * s).round(), (10.0 * s).round());
    let th = (1.0 * s).round().max(1.0);
    rect(&mut layers.chrome_fg, Rect { y: (plus.y + (plus.h - th) / 2.0).round(), h: th, ..plus }, muted);
    rect(&mut layers.chrome_fg, Rect { x: (plus.x + (plus.w - th) / 2.0).round(), w: th, ..plus }, muted);
    // Chevron for the menu: two short strokes would need rotation, so use a small glyph.
    glyph(
        &mut layers.chrome_fg,
        cache,
        t.menu.x + ((t.menu.w - layout.cell_w) / 2.0).round(),
        text_y(t.menu, ch),
        GlyphKey { c: '⌄', bold: false, italic: false },
        muted,
    );

    // Window controls, Windows 11 style.
    let icon = (10.0 * s).round();
    for (r, which) in [(t.minimize, Hit::Minimize), (t.maximize, Hit::Maximize), (t.close, Hit::Close)] {
        let hovered = hover == Some(which);
        let color = if which == Hit::Close && hovered { [1.0, 1.0, 1.0, 1.0] } else { muted };
        if hovered {
            let bg = if which == Hit::Close { [0.77, 0.17, 0.11, 1.0] } else { mix(chrome, fg, 0.08) };
            rect(&mut layers.chrome_bg, r, bg);
        }
        let ic = r.center(icon, icon);
        match which {
            Hit::Minimize => rect(&mut layers.chrome_fg, Rect { y: ic.y + (icon / 2.0).round(), h: th, ..ic }, color),
            Hit::Maximize if ui.maximized => {
                // Restore: two overlapping squares.
                let o = (2.0 * s).round();
                outline(&mut layers.chrome_fg, Rect { x: ic.x + o, y: ic.y, w: icon - o, h: icon - o }, color, th);
                outline(&mut layers.chrome_fg, Rect { x: ic.x, y: ic.y + o, w: icon - o, h: icon - o }, color, th);
            }
            Hit::Maximize => outline(&mut layers.chrome_fg, ic, color, th),
            _ => cross(&mut layers.chrome_fg, ic, color, 1.1 * s),
        }
    }
}

fn outline(out: &mut Vec<Instance>, r: Rect, color: Rgba, t: f32) {
    rect(out, Rect { h: t, ..r }, color);
    rect(out, Rect { y: r.y + r.h - t, h: t, ..r }, color);
    rect(out, Rect { w: t, ..r }, color);
    rect(out, Rect { x: r.x + r.w - t, w: t, ..r }, color);
}

fn paint_status(layers: &mut Layers, cache: &mut GlyphCache, palette: &Palette, layout: &Layout, status: &StatusView, time: f32) {
    let s = layout.scale;
    let r = layout.status;
    let chrome = palette.chrome;
    let fg = palette.foreground;
    rect(&mut layers.chrome_bg, r, chrome);
    let ty = text_y(r, layout.cell_h);
    let muted = mix(chrome, fg, 0.5);
    let label = mix(chrome, fg, 0.35);
    let warn = palette.colors[3];
    let gap = (18.0 * s).round();
    let meter_w = (36.0 * s).round();
    let meter_h = (4.0 * s).round().max(3.0);

    // Right segments, laid out from the right edge.
    let mut x = r.w - (12.0 * s).round();
    for seg in layout.status_right(status) {
        match seg {
            Segment::Text { text: t, warn: w } => {
                x -= text_width(cache, t);
                text(&mut layers.chrome_fg, cache, x, ty, t, if *w { warn } else { muted }, false, f32::MAX);
            }
            Segment::Badge { text: t, color } => {
                x -= text_width(cache, t);
                text(&mut layers.chrome_fg, cache, x, ty, t, *color, false, f32::MAX);
            }
            Segment::Meter { label: l, value, text: t } => {
                let hot = *value > 0.85;
                x -= text_width(cache, t);
                text(&mut layers.chrome_fg, cache, x, ty, t, if hot { warn } else { muted }, false, f32::MAX);
                x -= meter_w + (6.0 * s).round();
                let track = Rect { x, y: (r.y + (r.h - meter_h) / 2.0).round(), w: meter_w, h: meter_h };
                rrect(&mut layers.chrome_bg, track, mix(chrome, fg, 0.10), meter_h);
                let fill = (meter_w * value.clamp(0.0, 1.0)).max(meter_h);
                rrect(&mut layers.chrome_fg, Rect { w: fill, ..track }, if hot { warn } else { palette.accent }, meter_h);
                x -= text_width(cache, l) + (6.0 * s).round();
                text(&mut layers.chrome_fg, cache, x, ty, l, label, false, f32::MAX);
            }
        }
        x -= gap;
    }
    if let Some(keys) = &status.keys {
        let pad = KEYS_PAD * layout.cell_w;
        let w = text_width(cache, keys) + 2.0 * pad;
        x -= w;
        let h = (layout.cell_h + 4.0 * s).round().min(r.h);
        rrect(&mut layers.chrome_bg, Rect { x, y: (r.y + (r.h - h) / 2.0).round(), w, h }, palette.accent, (4.0 * s).round());
        // It comes and goes at the edge of your view, so it has to stand out.
        text(&mut layers.chrome_fg, cache, x + pad, ty, keys, chrome, true, f32::MAX);
        x -= gap;
    }
    let right_edge = x;

    let mut lx = (12.0 * s).round();
    if let Some(dot) = status.dot {
        let d = (7.0 * s).round();
        rrect(&mut layers.chrome_fg, Rect { x: lx, y: (r.y + (r.h - d) / 2.0).round(), w: d, h: d }, dot, d);
        lx += d + (8.0 * s).round();
    }
    if let Some((badge, color)) = &status.badge {
        let mut badge = badge.as_str();
        if let Some(rest) = badge.strip_prefix("✳ ") {
            spark(&mut layers.chrome_fg, lx + layout.cell_w / 2.0, ty + layout.cell_h / 2.0, layout.cell_w * 0.45, *color);
            lx += layout.cell_w * 2.0;
            badge = rest;
        }
        let max = (right_edge - lx - gap).max(0.0) * 0.8;
        lx += text(&mut layers.chrome_fg, cache, lx, ty, badge, *color, false, max) + gap;
    }
    let left_max = if status.progress.is_some() { r.w * 0.38 - lx } else { right_edge - lx - gap };
    text(&mut layers.chrome_fg, cache, lx, ty, &status.left, muted, false, left_max.max(0.0));

    if let Some(p) = status.progress {
        let x0 = (r.w * 0.40).round();
        let label_w = layout.cell_w * 5.0;
        let w = (right_edge - x0 - label_w - gap).max(layout.cell_w * 6.0);
        let bar = Rect { x: x0, y: (r.y + (r.h - meter_h) / 2.0).round(), w, h: meter_h };
        rrect(&mut layers.chrome_bg, bar, mix(chrome, fg, 0.10), meter_h);
        progress_bar(&mut layers.chrome_fg, bar, p, palette, time);
        let pct = match p {
            Progress::Normal(v) | Progress::Paused(v) | Progress::Error(v) => format!("{v}%"),
            Progress::Indeterminate => "···".into(),
        };
        text(&mut layers.chrome_fg, cache, x0 + w + (8.0 * s).round(), ty, &pct, progress_color(p, palette), false, label_w);
    }
}

fn paint_menu(layers: &mut Layers, cache: &mut GlyphCache, palette: &Palette, layout: &Layout, menu: &MenuView<'_>) {
    let s = layout.scale;
    let (frame, rows) = layout.menu_rects(menu.items.len());
    let fg = palette.foreground;
    let panel = mix(palette.chrome, fg, 0.06);
    let radius = (12.0 * s).round();

    rect(&mut layers.overlay_bg, Rect { x: 0.0, y: 0.0, w: layout.width, h: layout.height }, [0.0, 0.0, 0.0, 0.35]);
    // Soft shadow.
    for i in 1..=4 {
        let g = i as f32 * 3.0 * s;
        rrect(&mut layers.overlay_bg, frame.inset(-g, -g), [0.0, 0.0, 0.0, 0.10], radius + g);
    }
    rrect(&mut layers.overlay_bg, frame.inset(-1.0, -1.0), mix(panel, fg, 0.12), radius + 1.0);
    rrect(&mut layers.overlay_bg, frame, panel, radius);

    let header = Rect { h: rows.first().map_or(frame.h, |r| r.y - frame.y), ..frame };
    let pad = (16.0 * s).round();
    let muted = mix(panel, fg, 0.45);
    text(&mut layers.overlay_fg, cache, frame.x + pad, text_y(header, layout.cell_h), menu.title, muted, false, frame.w);
    let hint = "↑↓ Enter · Esc";
    let hw = text_width(cache, hint);
    text(&mut layers.overlay_fg, cache, frame.x + frame.w - pad - hw, text_y(header, layout.cell_h), hint, mix(panel, fg, 0.3), false, hw + 1.0);

    for (i, ((name, dot), r)) in menu.items.iter().zip(&rows).enumerate() {
        let selected = i == menu.selected;
        if selected {
            rrect(&mut layers.overlay_bg, *r, mix(panel, palette.accent, 0.18), (8.0 * s).round());
        }
        let ty = text_y(*r, layout.cell_h);
        let d = (8.0 * s).round();
        let mut x = r.x + (12.0 * s).round();
        rrect(&mut layers.overlay_fg, Rect { x, y: (r.y + (r.h - d) / 2.0).round(), w: d, h: d }, *dot, d);
        x += d + (12.0 * s).round();
        let color = if selected { fg } else { mix(panel, fg, 0.8) };
        let key = if i < 9 { format!("{}", i + 1) } else { String::new() };
        let kw = text_width(cache, &key);
        text(&mut layers.overlay_fg, cache, x, ty, name, color, selected, r.x + r.w - x - kw - pad);
        text(&mut layers.overlay_fg, cache, r.x + r.w - (12.0 * s).round() - kw, ty, &key, mix(panel, fg, 0.35), false, kw + 1.0);
    }
}

fn paint_search(layers: &mut Layers, cache: &mut GlyphCache, palette: &Palette, layout: &Layout, search: &SearchView<'_>, time: f32) {
    let s = layout.scale;
    let fg = palette.foreground;
    let panel = mix(palette.chrome, fg, 0.06);
    let border = mix(panel, fg, 0.14);
    let muted = mix(panel, fg, 0.45);
    let cw = layout.cell_w;
    let ch = layout.cell_h;

    let (bar, frame) = layout.search_rects();
    for i in 1..=3 {
        let g = i as f32 * 3.0 * s;
        rrect(&mut layers.overlay_bg, bar.inset(-g, -g), [0.0, 0.0, 0.0, 0.12], 10.0 * s + g);
    }
    rrect(&mut layers.overlay_bg, bar.inset(-1.0, -1.0), palette.accent, 10.0 * s + 1.0);
    rrect(&mut layers.overlay_bg, bar, panel, 10.0 * s);

    let ty = text_y(bar, ch);
    let pad = (12.0 * s).round();
    // Mode chips on the right.
    let chips = [("Buffer", !search.history_mode), ("History", search.history_mode)];
    let mut x = bar.x + bar.w - pad;
    for (label, active) in chips.iter().rev() {
        let w = text_width(cache, label) + (14.0 * s).round();
        x -= w;
        let chip = Rect { x, y: bar.y + (6.0 * s).round(), w, h: bar.h - (12.0 * s).round() };
        if *active {
            rrect(&mut layers.overlay_bg, chip, mix(panel, palette.accent, 0.25), (6.0 * s).round());
        }
        text(&mut layers.overlay_fg, cache, chip.x + (7.0 * s).round(), ty, label, if *active { fg } else { muted }, false, w);
        x -= (4.0 * s).round();
    }
    let status_w = text_width(cache, &search.status);
    x -= status_w + pad;
    text(&mut layers.overlay_fg, cache, x, ty, &search.status, muted, false, status_w + 1.0);
    let query_max = x - bar.x - pad * 2.0 - cw * 2.0;

    let mut qx = bar.x + pad;
    qx += text(&mut layers.overlay_fg, cache, qx, ty, "⌕ ", palette.accent, false, cw * 2.0);
    if search.query.is_empty() {
        text(&mut layers.overlay_fg, cache, qx, ty, "search…  Tab: history · Alt+R regex · Alt+W word", mix(panel, fg, 0.3), false, query_max);
    } else {
        // Show the end of long queries.
        let n = (query_max / cw) as usize;
        let shown = search.query.char_indices().map(|(i, _)| &search.query[i..]).find(|end| cells(end) <= n).unwrap_or_default();
        qx += text(&mut layers.overlay_fg, cache, qx, ty, shown, fg, false, query_max);
    }
    // Blinking caret.
    if (time * 1.6).fract() < 0.6 {
        rect(&mut layers.overlay_fg, Rect { x: qx + 1.0, y: ty, w: (2.0 * s).round(), h: ch }, palette.accent);
    }

    if !search.history_mode {
        return;
    }

    // History results panel below the bar.
    rrect(&mut layers.overlay_bg, frame.inset(-1.0, -1.0), border, 12.0 * s + 1.0);
    rrect(&mut layers.overlay_bg, frame, mix(palette.chrome, palette.background, 0.5), 12.0 * s);

    let row_h = (ch * 1.45).round();
    let ctx_lines = search.context.len().max(1) as f32;
    let ctx_h = if search.context.is_empty() { 0.0 } else { ctx_lines * ch + 2.0 * pad };
    let list = Rect { x: frame.x + pad * 0.5, y: frame.y + pad * 0.5, w: frame.w - pad, h: frame.h - ctx_h - pad };
    let visible = ((list.h / row_h).floor() as usize).max(1);
    let first = search.selected.saturating_sub(visible.saturating_sub(1));
    let when_w = cw * 22.0;
    let prof_w = cw * 14.0;
    let needle = search.query.to_lowercase();
    let smart = search.query.chars().any(char::is_uppercase);

    if search.results.is_empty() {
        let msg = if search.query.is_empty() { "type to search everything printed in any tab" } else { search.status.as_str() };
        text(&mut layers.overlay_fg, cache, list.x + pad, list.y + pad, msg, muted, false, list.w);
    }
    for (i, row) in search.results.iter().enumerate().skip(first).take(visible) {
        let r = Rect { y: list.y + (i - first) as f32 * row_h, h: row_h, ..list };
        let selected = i == search.selected;
        if selected {
            rrect(&mut layers.overlay_bg, r, mix(panel, palette.accent, 0.2), (7.0 * s).round());
        }
        let ty = text_y(r, ch);
        let mut x = r.x + pad;
        text(&mut layers.overlay_fg, cache, x, ty, &row.when, muted, false, when_w);
        x += when_w;
        text(&mut layers.overlay_fg, cache, x, ty, &row.profile, mix(panel, palette.accent, 0.7), false, prof_w - cw);
        x += prof_w;
        // Highlight the matched part of the line.
        let hay = if smart { row.text.clone() } else { row.text.to_lowercase() };
        let needle = if smart { search.query.to_string() } else { needle.clone() };
        if let Some(byte) = hay.find(&needle).filter(|_| !needle.is_empty()) {
            let start = cells(&hay[..byte]) as f32;
            let len = cells(&needle) as f32;
            let avail = (r.x + r.w - x - pad) / cw;
            if start < avail {
                let hl = Rect { x: x + start * cw, y: ty, w: (len.min(avail - start)) * cw, h: ch };
                rrect(&mut layers.overlay_bg, hl, mix(panel, palette.colors[3], 0.45), 3.0 * s);
            }
        }
        text(&mut layers.overlay_fg, cache, x, ty, &row.text, if selected { fg } else { mix(panel, fg, 0.85) }, false, r.x + r.w - x - pad);
    }

    if !search.context.is_empty() {
        let c = Rect { x: frame.x, y: frame.y + frame.h - ctx_h, w: frame.w, h: ctx_h };
        rect(&mut layers.overlay_bg, Rect { x: c.x + pad, y: c.y, w: c.w - 2.0 * pad, h: 1.0 }, border);
        for (i, (when, line, hit)) in search.context.iter().enumerate() {
            let y = c.y + pad + i as f32 * ch;
            let color = if *hit { fg } else { mix(panel, fg, 0.55) };
            if *hit {
                rrect(&mut layers.overlay_bg, Rect { x: c.x + pad * 0.5, y, w: c.w - pad, h: ch }, mix(panel, palette.accent, 0.12), 4.0 * s);
            }
            text(&mut layers.overlay_fg, cache, c.x + pad, y, when, muted, false, cw * 10.0);
            text(&mut layers.overlay_fg, cache, c.x + pad + cw * 10.0, y, line, color, false, c.w - cw * 10.0 - 2.0 * pad);
        }
    }
}

/// The ✳ mark for a tab running Claude Code: pulses while working, gets a ring when it needs input.
#[allow(clippy::too_many_arguments)]
fn claude_mark(
    fg_layer: &mut Vec<Instance>,
    bg_layer: &mut Vec<Instance>,
    cache: &mut GlyphCache,
    x: f32,
    y: f32,
    cell_w: f32,
    mark: ClaudeMark,
    palette: &Palette,
    time: f32,
    focus: f32,
) {
    let h = cache.metrics.height;
    let (cx, cy) = (x + cell_w / 2.0, y + h / 2.0);
    match mark {
        ClaudeMark::Working => {
            let pulse = (time * 3.0).sin().abs();
            glow(bg_layer, Rect { x: cx - cell_w, y: cy - cell_w, w: cell_w * 2.0, h: cell_w * 2.0 }, with_alpha(CLAUDE_COLOR, 0.35 * pulse * focus), cell_w * 0.7);
            spark(fg_layer, cx, cy, cell_w * (0.48 + 0.06 * pulse), with_alpha(CLAUDE_COLOR, (0.7 + 0.3 * pulse) * focus));
        }
        // Steady: nothing moves here until that work is done.
        ClaudeMark::Background => {
            let ring = cell_w * 1.3;
            rrect(bg_layer, Rect { x: cx - ring / 2.0, y: cy - ring / 2.0, w: ring, h: ring }, with_alpha(CLAUDE_COLOR, 0.22 * focus), ring);
            spark(fg_layer, cx, cy, cell_w * 0.42, with_alpha(CLAUDE_COLOR, 0.8 * focus));
        }
        // A check or a cross, so it's not only the color that sets them apart from the rest.
        ClaudeMark::Done => {
            text(fg_layer, cache, x, y, "✓", with_alpha(palette.colors[2], focus), true, f32::MAX);
        }
        ClaudeMark::Failed => {
            text(fg_layer, cache, x, y, "✕", with_alpha(palette.colors[1], focus), true, f32::MAX);
        }
        ClaudeMark::Idle => spark(fg_layer, cx, cy, cell_w * 0.48, with_alpha(CLAUDE_COLOR, 0.55 * focus)),
        ClaudeMark::NeedsInput => {
            let yellow = palette.colors[3];
            let ring = cell_w * 1.3;
            rrect(bg_layer, Rect { x: cx - ring / 2.0, y: cy - ring / 2.0, w: ring, h: ring }, with_alpha(yellow, 0.25 * focus), ring);
            let d = cell_w * 0.7;
            rrect(fg_layer, Rect { x: cx - d / 2.0, y: cy - d / 2.0, w: d, h: d }, with_alpha(yellow, focus), d);
        }
    }
}

/// Claude's eight-ray spark, drawn as shapes so it never falls back to an emoji font.
pub(crate) fn spark(out: &mut Vec<Instance>, cx: f32, cy: f32, r: f32, color: Rgba) {
    let t = (r * 0.3).max(1.5);
    rrect(out, Rect { x: cx - r, y: cy - t / 2.0, w: 2.0 * r, h: t }, color, t / 2.0);
    rrect(out, Rect { x: cx - t / 2.0, y: cy - r, w: t, h: 2.0 * r }, color, t / 2.0);
    let a = r * std::f32::consts::SQRT_2 * 0.92;
    out.push(Instance { pos: [cx - a / 2.0, cy - a / 2.0], size: [a, a], uv: GlyphCache::white_uv(), color, mode: -1.0 - t });
}

fn paint_agents(layers: &mut Layers, cache: &mut GlyphCache, palette: &Palette, layout: &Layout, agents: &AgentsView, time: f32) {
    let s = layout.scale;
    let fg = palette.foreground;
    let panel = mix(palette.chrome, fg, 0.06);
    let muted = mix(panel, fg, 0.45);
    let cw = layout.cell_w;
    let ch = layout.cell_h;
    let pad = (16.0 * s).round();
    let line = (ch * 1.3).round();

    // Height: header + per session two lines + subagents.
    let rows: f32 = agents.sessions.iter().map(|a| 2.0 + a.subagents.len() as f32 + 0.6).sum();
    let header = (40.0 * s).round();
    let w = (cw * 72.0).min(layout.width - 40.0 * s).round();
    let h = (header + rows.max(2.0) * line + pad).min(layout.status.y - layout.tab_bar.h - 40.0 * s);
    let frame = Rect { x: ((layout.width - w) / 2.0).round(), y: (layout.tab_bar.h + 32.0 * s).round(), w, h };

    rect(&mut layers.overlay_bg, Rect { x: 0.0, y: 0.0, w: layout.width, h: layout.height }, [0.0, 0.0, 0.0, 0.35]);
    for i in 1..=4 {
        let g = i as f32 * 3.0 * s;
        rrect(&mut layers.overlay_bg, frame.inset(-g, -g), [0.0, 0.0, 0.0, 0.10], 12.0 * s + g);
    }
    rrect(&mut layers.overlay_bg, frame.inset(-1.0, -1.0), mix(panel, CLAUDE_COLOR, 0.5), 12.0 * s + 1.0);
    rrect(&mut layers.overlay_bg, frame, panel, 12.0 * s);

    let head = Rect { h: header, ..frame };
    let ty = text_y(head, ch);
    let mut hx = frame.x + pad;
    hx += text(&mut layers.overlay_fg, cache, hx, ty, "✳ ", CLAUDE_COLOR, true, cw * 2.0);
    text(&mut layers.overlay_fg, cache, hx, ty, "Claude Code sessions", fg, true, frame.w);
    let hint = "↑↓ Enter: go to tab · Esc";
    let hw = text_width(cache, hint);
    text(&mut layers.overlay_fg, cache, frame.x + frame.w - pad - hw, ty, hint, mix(panel, fg, 0.3), false, hw + 1.0);

    if agents.sessions.is_empty() {
        let msg = "No Claude Code sessions yet. To connect Claude Code: Ctrl+Shift+P, then \"Install Claude Code hooks\".";
        text(&mut layers.overlay_fg, cache, frame.x + pad, frame.y + header, msg, muted, false, frame.w - 2.0 * pad);
        return;
    }

    let mut y = frame.y + header;
    let bottom = frame.y + frame.h - pad * 0.5;
    for (i, a) in agents.sessions.iter().enumerate() {
        if y + line * 2.0 > bottom {
            break;
        }
        let block_h = line * (2.0 + a.subagents.len() as f32) + line * 0.3;
        let block = Rect { x: frame.x + pad * 0.5, y, w: frame.w - pad, h: block_h.min(bottom - y) };
        if i == agents.selected {
            rrect(&mut layers.overlay_bg, block, mix(panel, CLAUDE_COLOR, 0.12), (8.0 * s).round());
        }
        let x0 = block.x + pad * 0.5;
        let ty = y + ((line - ch) / 2.0).round();
        claude_mark(&mut layers.overlay_fg, &mut layers.overlay_bg, cache, x0, ty, cw, a.mark, palette, time, 1.0);
        let mut x = x0 + cw * 2.0;
        x += text(&mut layers.overlay_fg, cache, x, ty, &a.tab, mix(panel, palette.accent, 0.8), false, cw * 22.0) + cw * 2.0;
        text(&mut layers.overlay_fg, cache, x, ty, &a.headline, fg, true, block.x + block.w - x - pad * 0.5);
        y += line;
        let ty = y + ((line - ch) / 2.0).round();
        text(&mut layers.overlay_fg, cache, x0 + cw * 2.0, ty, &a.detail, muted, false, block.w - cw * 3.0);
        y += line;
        for (label, running, when) in &a.subagents {
            if y + line > bottom {
                break;
            }
            let ty = y + ((line - ch) / 2.0).round();
            let (mark, color) = if *running { ("◐", CLAUDE_COLOR) } else { ("✓", palette.colors[2]) };
            let sx = x0 + cw * 4.0;
            text(&mut layers.overlay_fg, cache, sx, ty, mark, color, false, cw * 2.0);
            let ww = text_width(cache, when);
            text(&mut layers.overlay_fg, cache, block.x + block.w - pad * 0.5 - ww, ty, when, muted, false, ww + 1.0);
            text(&mut layers.overlay_fg, cache, sx + cw * 2.0, ty, label, if *running { fg } else { muted }, false, block.w - cw * 8.0 - ww - pad);
            y += line;
        }
        y += line * 0.3;
    }
}

fn paint_commands(layers: &mut Layers, cache: &mut GlyphCache, palette: &Palette, layout: &Layout, view: &CommandsView<'_>, time: f32) {
    let s = layout.scale;
    let fg = palette.foreground;
    let panel = mix(palette.chrome, fg, 0.06);
    let muted = mix(panel, fg, 0.45);
    let (cw, ch) = (layout.cell_w, layout.cell_h);
    let pad = (14.0 * s).round();
    let radius = (12.0 * s).round();
    let row_h = (ch * 1.55).round();
    let input_h = (ch * 2.4).round();
    let max_rows = (((layout.height * 0.6) - input_h) / row_h).floor().clamp(3.0, 12.0) as usize;
    let shown = view.items.len().min(max_rows);
    let w = (cw * 70.0).min(layout.width - 40.0 * s).round();
    let h = input_h + shown.max(1) as f32 * row_h + pad * 0.6;
    let frame = Rect { x: ((layout.width - w) / 2.0).round(), y: (layout.tab_bar.h + 24.0 * s).round(), w, h };

    rect(&mut layers.overlay_bg, Rect { x: 0.0, y: 0.0, w: layout.width, h: layout.height }, [0.0, 0.0, 0.0, 0.35]);
    glow(&mut layers.overlay_bg, frame.inset(-18.0 * s, -18.0 * s), [0.0, 0.0, 0.0, 0.45], 18.0 * s);
    rrect(&mut layers.overlay_bg, frame.inset(-1.0, -1.0), mix(panel, palette.accent, 0.35), radius + 1.0);
    rrect(&mut layers.overlay_bg, frame, panel, radius);

    // Input line.
    let input = Rect { h: input_h, ..frame };
    let ty = text_y(input, ch);
    let mut x = frame.x + pad;
    x += text(&mut layers.overlay_fg, cache, x, ty, "❯ ", palette.accent, true, cw * 2.0);
    if view.query.is_empty() {
        text(&mut layers.overlay_fg, cache, x + cw * 0.4, ty, view.placeholder, mix(panel, fg, 0.3), false, frame.w - 2.0 * pad);
    }
    x += text(&mut layers.overlay_fg, cache, x, ty, view.query, fg, false, frame.w - 2.0 * pad);
    if (time * 2.0).fract() < 0.6 {
        rect(&mut layers.overlay_fg, Rect { x: x + 1.0, y: ty, w: (2.0 * s).round(), h: ch }, palette.accent);
    }
    let count = format!("{}", view.items.len());
    let cwid = text_width(cache, &count);
    text(&mut layers.overlay_fg, cache, frame.x + frame.w - pad - cwid, ty, &count, mix(panel, fg, 0.3), false, cwid + 1.0);
    rect(&mut layers.overlay_bg, Rect { x: frame.x, y: frame.y + input_h - 1.0, w: frame.w, h: 1.0 }, mix(panel, fg, 0.1));

    if view.items.is_empty() {
        let r = Rect { y: frame.y + input_h, h: row_h, ..frame };
        text(&mut layers.overlay_fg, cache, frame.x + pad, text_y(r, ch), "No matches", muted, false, frame.w);
        return;
    }
    // Keep the selection in view.
    let first = view.selected.saturating_sub(shown.saturating_sub(1));
    for (i, item) in view.items.iter().enumerate().skip(first).take(shown) {
        let r = Rect { x: frame.x + pad * 0.4, y: frame.y + input_h + pad * 0.3 + (i - first) as f32 * row_h, w: frame.w - pad * 0.8, h: row_h };
        let selected = i == view.selected;
        if selected {
            rrect(&mut layers.overlay_bg, r, mix(panel, palette.accent, 0.16), (8.0 * s).round());
            rrect(&mut layers.overlay_bg, Rect { x: r.x, y: r.y + r.h * 0.25, w: (3.0 * s).round(), h: r.h * 0.5 }, palette.accent, 2.0 * s);
        }
        let ty = text_y(r, ch);
        let mut x = r.x + pad;
        if let Some(dot) = item.dot {
            let d = (8.0 * s).round();
            rrect(&mut layers.overlay_fg, Rect { x, y: (r.y + (r.h - d) / 2.0).round(), w: d, h: d }, dot, d);
        }
        x += cw * 1.6;
        let hw = text_width(cache, &item.hint);
        let max = ((r.x + r.w - pad - hw - x - cw) / cw).floor().max(0.0) as usize;
        let base = if selected { fg } else { mix(panel, fg, 0.82) };
        for (ci, c) in fit_cells(&item.label, max).chars().enumerate() {
            let hit = item.matched.contains(&ci);
            let color = if hit { palette.accent } else { base };
            glyph(&mut layers.overlay_fg, cache, x, ty, GlyphKey { c, bold: hit, italic: false }, color);
            x += char_cells(c) as f32 * cw;
        }
        text(&mut layers.overlay_fg, cache, r.x + r.w - pad - hw, ty, &item.hint, mix(panel, fg, 0.38), false, hw + 1.0);
    }
}

fn paint_tooltip(layers: &mut Layers, cache: &mut GlyphCache, palette: &Palette, layout: &Layout, tip: &TooltipView) {
    let s = layout.scale;
    let fg = palette.foreground;
    let panel = mix(palette.chrome, fg, 0.08);
    let pad = (10.0 * s).round();
    let gap = (8.0 * s).round();
    let max_w = (layout.width - 24.0 * s).max(100.0);
    let tw = text_width(cache, &tip.text);
    let hw = text_width(cache, &tip.hint);
    let titlew = tip.title.as_deref().map_or(0.0, |t| text_width(cache, t) * 1.05);
    let w = (tw.max(hw).max(titlew) + 2.0 * pad).min(max_w).round();
    let line = layout.cell_h;
    let rows = 1 + usize::from(!tip.hint.is_empty()) + usize::from(tip.title.is_some());
    let h = (line * rows as f32 + 2.0 * (6.0 * s)).round();
    // Above the link if it fits, otherwise below it.
    let above = tip.anchor.y - gap - h;
    let y = if above >= layout.tab_bar.h { above } else { tip.anchor.y + tip.anchor.h + gap };
    let x = tip.anchor.x.min(layout.width - w - 12.0 * s).max(12.0 * s);
    let r = Rect { x: x.round(), y: y.round(), w, h };
    let radius = (8.0 * s).round();
    glow(&mut layers.overlay_bg, r.inset(-10.0 * s, -10.0 * s), [0.0, 0.0, 0.0, 0.30], 10.0 * s);
    rrect(&mut layers.overlay_bg, r.inset(-1.0, -1.0), mix(panel, fg, 0.16), radius + 1.0);
    rrect(&mut layers.overlay_bg, r, panel, radius);
    let mut top = r.y + (6.0 * s).round();
    if let Some(title) = &tip.title {
        text(&mut layers.overlay_fg, cache, r.x + pad, top, title, fg, true, r.w - 2.0 * pad);
        top += line;
    }
    let text_color = if tip.title.is_some() { mix(panel, palette.accent, 0.85) } else { fg };
    text(&mut layers.overlay_fg, cache, r.x + pad, top, &tip.text, text_color, false, r.w - 2.0 * pad);
    if !tip.hint.is_empty() {
        text(&mut layers.overlay_fg, cache, r.x + pad, top + line, &tip.hint, mix(panel, fg, 0.5), false, r.w - 2.0 * pad);
    }
}

fn paint_context_menu(layers: &mut Layers, cache: &mut GlyphCache, palette: &Palette, layout: &Layout, menu: &ContextMenuView) {
    let s = layout.scale;
    let (frame, rows) = layout.context_menu_rects(menu.x, menu.y, menu.items.len());
    let fg = palette.foreground;
    let panel = mix(palette.chrome, fg, 0.07);
    let radius = (10.0 * s).round();
    glow(&mut layers.overlay_bg, frame.inset(-12.0 * s, -12.0 * s), [0.0, 0.0, 0.0, 0.35], 12.0 * s);
    rrect(&mut layers.overlay_bg, frame.inset(-1.0, -1.0), mix(panel, fg, 0.14), radius + 1.0);
    rrect(&mut layers.overlay_bg, frame, panel, radius);
    let pad = (12.0 * s).round();
    for (i, ((label, hint, enabled), r)) in menu.items.iter().zip(&rows).enumerate() {
        let selected = menu.selected == Some(i) && *enabled;
        if selected {
            rrect(&mut layers.overlay_bg, *r, mix(panel, palette.accent, 0.22), (7.0 * s).round());
        }
        let ty = text_y(*r, layout.cell_h);
        let color = if !*enabled { mix(panel, fg, 0.35) } else if selected { fg } else { mix(panel, fg, 0.85) };
        let hw = text_width(cache, hint);
        text(&mut layers.overlay_fg, cache, r.x + pad, ty, label, color, false, r.w - 3.0 * pad - hw);
        text(&mut layers.overlay_fg, cache, r.x + r.w - pad - hw, ty, hint, mix(panel, fg, 0.4), false, hw + 1.0);
    }
}

/// Quick select labels, copy mode's cursor, the sticky header, the scrollbar and the
/// broadcast outline.
fn paint_pane_extras<T: EventListener>(layers: &mut Layers, cache: &mut GlyphCache, palette: &Palette, layout: &Layout, pane: &PaneView<'_, T>) {
    let s = layout.scale;
    let (cw, ch) = (layout.cell_w, layout.cell_h);
    let g = pane.grid;
    let cols = pane.term.columns();
    let cell = |line: usize, col: usize| Rect { x: g.x + col as f32 * cw, y: g.y + line as f32 * ch, w: cw, h: ch };

    if !pane.hints.is_empty() {
        // Dim the text so the targets stand out.
        let bg = palette.resolve(Color::Named(NamedColor::Background), pane.term.colors());
        rect(&mut layers.chrome_bg, g, with_alpha(bg, 0.55));
        let hi = mix(bg, palette.accent, 0.22);
        for h in pane.hints.iter().filter(|h| h.typed <= h.label.len()) {
            for line in h.start.0..=h.end.0.min(pane.lines.saturating_sub(1)) {
                let from = if line == h.start.0 { h.start.1 } else { 0 };
                let to = if line == h.end.0 { h.end.1 } else { cols.saturating_sub(1) };
                let r = Rect { w: (to + 1 - from.min(to)) as f32 * cw, ..cell(line, from) };
                rect(&mut layers.chrome_bg, r, with_alpha(hi, 0.85));
                // The target's own text, on top of the dimming.
                for col in from..=to {
                    let c = pane.term.grid()[Point::new(Line(line as i32 - pane.term.grid().display_offset() as i32), Column(col))].c;
                    glyph(&mut layers.chrome_fg, cache, g.x + col as f32 * cw, g.y + line as f32 * ch, GlyphKey { c, bold: false, italic: false }, palette.foreground);
                }
            }
            let r = cell(h.start.0, h.start.1);
            let w = (text_width(cache, &h.label) + 4.0 * s).round();
            let badge = Rect { x: (r.x - 2.0 * s).round(), y: r.y, w, h: ch };
            rrect(&mut layers.overlay_bg, badge, palette.colors[3], (3.0 * s).round());
            let mut x = badge.x + 2.0 * s;
            for (i, c) in h.label.chars().enumerate() {
                let color = if i < h.typed { with_alpha(palette.background, 0.45) } else { [0.05, 0.05, 0.07, 1.0] };
                glyph(&mut layers.overlay_fg, cache, x, r.y, GlyphKey { c: c.to_ascii_uppercase(), bold: true, italic: false }, color);
                x += cw;
            }
        }
    }

    if !pane.masked.is_empty() {
        let bg = palette.resolve(Color::Named(NamedColor::Background), pane.term.colors());
        let dot = mix(bg, palette.foreground, 0.45);
        for &(line, col) in pane.masked.iter().filter(|(l, c)| *l < pane.lines && *c < cols) {
            let r = cell(line, col);
            rect(&mut layers.chrome_bg, r, bg);
            glyph(&mut layers.chrome_fg, cache, r.x, r.y, GlyphKey { c: '•', bold: false, italic: false }, dot);
        }
    }

    if let Some((line, col)) = pane.copy_cursor.filter(|&(l, _)| l < pane.lines) {
        let r = cell(line, col);
        let t = (s * 1.5).round().max(1.0);
        rect(&mut layers.grid_bg, r, with_alpha(palette.colors[3], 0.35));
        for e in [
            Rect { h: t, ..r },
            Rect { y: r.y + r.h - t, h: t, ..r },
            Rect { w: t, ..r },
            Rect { x: r.x + r.w - t, w: t, ..r },
        ] {
            rect(&mut layers.grid_fg, e, palette.colors[3]);
        }
    }

    if let Some(h) = &pane.header {
        let bg = mix(palette.background, palette.chrome, 0.6);
        // Exactly the top row, plus the padding above it.
        let bar = Rect { x: g.x - 4.0 * s, y: g.y - 4.0 * s, w: g.w + 8.0 * s, h: ch + 4.0 * s };
        glow(&mut layers.chrome_bg, Rect { y: bar.y + bar.h - 4.0 * s, h: 10.0 * s, ..bar }, [0.0, 0.0, 0.0, 0.25], 5.0 * s);
        rect(&mut layers.chrome_bg, bar, bg);
        rect(&mut layers.chrome_bg, Rect { y: bar.y + bar.h - s.round().max(1.0), h: s.round().max(1.0), ..bar }, mix(bg, palette.foreground, 0.12));
        let color = match h.failed {
            Some(true) => palette.colors[1],
            Some(false) => palette.colors[2],
            None => mix(bg, palette.foreground, 0.5),
        };
        let ty = g.y;
        let dw = text_width(cache, &h.detail);
        text(&mut layers.chrome_fg, cache, g.x, ty, "↑", color, true, cw * 2.0);
        text(&mut layers.chrome_fg, cache, g.x + cw * 2.0, ty, &h.command, palette.foreground, true, g.w - dw - cw * 4.0);
        text(&mut layers.chrome_fg, cache, g.x + g.w - dw, ty, &h.detail, color, false, dw + 1.0);
    }

    if let Some(sb) = pane.scrollbar.as_ref().filter(|b| b.alpha > 0.0) {
        let a = sb.alpha;
        let fg = palette.foreground;
        rrect(&mut layers.chrome_bg, sb.track, with_alpha(fg, 0.06 * a), sb.track.w / 2.0);
        for &(at, color) in &sb.marks {
            let y = (sb.track.y + at.clamp(0.0, 1.0) * (sb.track.h - 2.0 * s)).round();
            rect(&mut layers.chrome_bg, Rect { x: sb.track.x - s, y, w: sb.track.w + 2.0 * s, h: (2.0 * s).round().max(2.0) }, with_alpha(color, a));
        }
        rrect(&mut layers.chrome_bg, sb.thumb_rect(), with_alpha(fg, 0.35 * a), sb.track.w / 2.0);
    }

    if pane.flash > 0.0 {
        rect(&mut layers.chrome_bg, g.inset(-4.0 * s, -4.0 * s), with_alpha(palette.foreground, 0.10 * pane.flash));
    }

    if pane.broadcast {
        let r = g.inset(-5.0 * s, -5.0 * s);
        outline(&mut layers.chrome_bg, r, with_alpha(palette.colors[3], 0.8), (1.5 * s).round().max(1.0));
    }
}

fn paint_side_panel(layers: &mut Layers, cache: &mut GlyphCache, palette: &Palette, layout: &Layout, view: &SidePanelView) {
    let s = layout.scale;
    let r = layout.side;
    if r.w <= 0.0 {
        return;
    }
    let fg = palette.foreground;
    let bg = palette.chrome;
    let muted = mix(bg, fg, 0.5);
    let faint = mix(bg, fg, 0.32);
    let ch = layout.cell_h;
    let cw = layout.cell_w;
    rect(&mut layers.chrome_bg, r, bg);
    // A 1px rule against the terminal.
    rect(&mut layers.chrome_bg, Rect { x: r.x, y: r.y, w: s.round().max(1.0), h: r.h }, mix(bg, fg, 0.14));
    let head = layout.side_head(view);
    for (rr, hit) in layout.side_panel_items(view) {
        let hovered = view.hover == Some(hit);
        match hit {
            SideHit::Tab(i) => {
                let active = i == view.active;
                text(&mut layers.chrome_fg, cache, rr.x + head.pad, text_y(rr, ch), &head.tabs[i].1, if active { fg } else if hovered { mix(bg, fg, 0.75) } else { muted }, active, rr.w - head.pad);
                if active {
                    rect(&mut layers.chrome_fg, Rect { x: rr.x + head.pad, y: rr.y + rr.h - (2.0 * s).round(), w: (rr.w - 2.0 * head.pad).max(0.0), h: (2.0 * s).round() }, palette.accent);
                }
            }
            SideHit::Close => {
                if hovered {
                    rrect(&mut layers.chrome_bg, rr.inset(4.0 * s, 4.0 * s), mix(bg, fg, 0.1), (5.0 * s).round());
                }
                let gw = text_width(cache, "×");
                text(&mut layers.chrome_fg, cache, rr.x + (rr.w - gw) / 2.0, text_y(rr, ch), "×", if hovered { fg } else { muted }, false, rr.w);
            }
            SideHit::Button(i, j) => {
                let SideItem::Buttons(bs) = &view.items[i] else { continue };
                let (label, enabled) = &bs[j];
                let fill = if hovered && *enabled { mix(bg, palette.accent, 0.3) } else { mix(bg, fg, 0.08) };
                rrect(&mut layers.chrome_bg, rr, fill, (5.0 * s).round());
                text(&mut layers.chrome_fg, cache, rr.x + cw, text_y(rr, ch), label, if *enabled { fg } else { faint }, false, rr.w);
            }
            SideHit::Row(i) => match &view.items[i] {
                SideItem::Section(t) => {
                    text(&mut layers.chrome_fg, cache, rr.x, rr.y + rr.h - ch - (2.0 * s).round(), t, faint, true, rr.w);
                }
                SideItem::Line { spans, indent, clickable } => {
                    if hovered && *clickable {
                        rrect(&mut layers.chrome_bg, rr.inset(-4.0 * s, 0.0), mix(bg, fg, 0.08), (4.0 * s).round());
                    }
                    let mut x = rr.x + *indent as f32 * cw;
                    for (t, c, bold) in spans {
                        if x >= rr.x + rr.w {
                            break;
                        }
                        x += text(&mut layers.chrome_fg, cache, x, rr.y, t, *c, *bold, rr.x + rr.w - x);
                    }
                }
                SideItem::Bar { label, value, text: t, color } => {
                    let ty = text_y(rr, ch);
                    let lw = cw * 9.0;
                    text(&mut layers.chrome_fg, cache, rr.x, ty, label, muted, false, lw);
                    let tw = (cells(t) as f32 + 1.0) * cw;
                    let bar = Rect { x: rr.x + lw, y: (rr.y + rr.h / 2.0 - 3.0 * s).round(), w: (rr.w - lw - tw).max(cw * 4.0), h: (6.0 * s).round() };
                    rrect(&mut layers.chrome_bg, bar, mix(bg, fg, 0.1), bar.h / 2.0);
                    rrect(&mut layers.chrome_fg, Rect { w: (bar.w * value.clamp(0.0, 1.0)).max(bar.h), ..bar }, *color, bar.h / 2.0);
                    text(&mut layers.chrome_fg, cache, bar.x + bar.w + cw, ty, t, fg, false, tw);
                }
                SideItem::Buttons(_) | SideItem::Gap => {}
            },
        }
    }
}

fn paint_theme_builder(layers: &mut Layers, cache: &mut GlyphCache, palette: &Palette, layout: &Layout, tb: &ThemeBuilderView, time: f32) {
    let s = layout.scale;
    let r = layout.theme_builder_rects(tb.themes.len());
    let fg = palette.foreground;
    let panel = mix(palette.chrome, fg, 0.06);
    let muted = mix(panel, fg, 0.5);
    let faint = mix(panel, fg, 0.3);
    let accent = palette.accent;
    let ch = layout.cell_h;
    let radius = (12.0 * s).round();
    let out_bg = &mut layers.overlay_bg;
    glow(out_bg, r.panel.inset(-14.0 * s, -14.0 * s), [0.0, 0.0, 0.0, 0.4], 14.0 * s);
    rrect(out_bg, r.panel.inset(-1.0, -1.0), mix(panel, fg, 0.14), radius + 1.0);
    rrect(out_bg, r.panel, panel, radius);

    // Title: the theme's name, with a dot while it has unsaved changes.
    let ty = text_y(r.title, ch);
    let tw = text(&mut layers.overlay_fg, cache, r.title.x, ty, "Theme builder", fg, true, r.title.w);
    let name = if tb.dirty { format!("{} ● edited", tb.name) } else { tb.name.clone() };
    text(&mut layers.overlay_fg, cache, r.title.x + tw + layout.cell_w * 2.0, ty, &name, if tb.dirty { palette.colors[3] } else { muted }, false, r.title.w - tw - layout.cell_w * 2.0);

    let section = |layers: &mut Layers, cache: &mut GlyphCache, rr: Rect, label: &str, focused: bool| {
        let c = if focused { accent } else { faint };
        text(&mut layers.overlay_fg, cache, rr.x, rr.y + rr.h - ch - (2.0 * s).round(), label, c, true, rr.w);
    };
    section(layers, cache, r.theme_label, "THEMES", tb.focus == 0);
    for (i, (card, row)) in tb.themes.iter().zip(&r.theme_rows).enumerate() {
        let selected = tb.selected_theme == Some(i);
        if selected {
            let c = if tb.focus == 0 { mix(panel, accent, 0.22) } else { mix(panel, fg, 0.08) };
            rrect(&mut layers.overlay_bg, *row, c, (7.0 * s).round());
        }
        // A tiny terminal: the theme's background with its colors on it.
        let sw = Rect { x: row.x + (6.0 * s).round(), y: row.y + (4.0 * s).round(), w: (row.h - 8.0 * s) * 3.2, h: row.h - (8.0 * s).round() };
        if let Some(bg) = card.swatch.first() {
            rrect(&mut layers.overlay_bg, sw, *bg, (4.0 * s).round());
        }
        let dots = card.swatch.len().saturating_sub(1).max(1) as f32;
        let dw = ((sw.w - 8.0 * s) / dots).floor();
        for (k, c) in card.swatch.iter().skip(1).enumerate() {
            let d = Rect { x: sw.x + 4.0 * s + dw * k as f32, y: sw.y + sw.h * 0.3, w: (dw - 2.0 * s).max(2.0), h: sw.h * 0.4 };
            rrect(&mut layers.overlay_bg, d, *c, (2.0 * s).round());
        }
        let tx = sw.x + sw.w + (10.0 * s).round();
        let color = if selected { fg } else { mix(panel, fg, 0.8) };
        let label = if card.custom { format!("{}  ·  yours", card.name) } else { card.name.clone() };
        let w = text(&mut layers.overlay_fg, cache, tx, text_y(*row, ch), &label, color, selected, row.x + row.w - tx);
        if card.current {
            text(&mut layers.overlay_fg, cache, tx + w + layout.cell_w, text_y(*row, ch), "✓ in use", palette.colors[2], false, row.x + row.w - tx - w);
        }
    }

    section(layers, cache, r.colors_label, "COLORS", tb.focus == 1);
    for (i, (c, chip)) in tb.chips.iter().zip(&r.chips).enumerate() {
        let selected = i == tb.selected_chip;
        if selected {
            let ring = if tb.focus >= 1 { accent } else { mix(panel, fg, 0.5) };
            rrect(&mut layers.overlay_bg, chip.inset(-3.0 * s, -3.0 * s), ring, (9.0 * s).round());
            rrect(&mut layers.overlay_bg, chip.inset(-s, -s), panel, (8.0 * s).round());
        }
        rrect(&mut layers.overlay_bg, *chip, mix(panel, fg, 0.18), (7.0 * s).round());
        rrect(&mut layers.overlay_bg, chip.inset(1.0, 1.0), *c, (7.0 * s).round());
    }
    // The selected color's name and value, or the line being typed.
    let iy = text_y(r.info, ch);
    match &tb.input {
        Some((label, typed)) => {
            let lw = text(&mut layers.overlay_fg, cache, r.info.x, iy, label, muted, false, r.info.w);
            let tw = text(&mut layers.overlay_fg, cache, r.info.x + lw + layout.cell_w, iy, typed, fg, true, r.info.w - lw);
            if (time * 2.0).fract() < 0.6 {
                rect(&mut layers.overlay_fg, Rect { x: r.info.x + lw + layout.cell_w + tw + 1.0, y: iy, w: (2.0 * s).round(), h: ch }, accent);
            }
        }
        None => {
            let lw = text(&mut layers.overlay_fg, cache, r.info.x, iy, &tb.chip_label, fg, true, r.info.w);
            text(&mut layers.overlay_fg, cache, r.info.x + lw + layout.cell_w * 2.0, iy, &tb.chip_hex, muted, false, r.info.w - lw);
        }
    }

    // Hue / saturation / lightness sliders, drawn as gradients.
    for (k, (sl, label)) in r.sliders.iter().zip(["Hue", "Saturation", "Lightness"]).enumerate() {
        let active = tb.focus == 2 && tb.channel == k;
        let ly = text_y(*sl, ch);
        let label_w = layout.cell_w * 11.0;
        text(&mut layers.overlay_fg, cache, sl.x, ly, label, if active { accent } else { muted }, active, label_w);
        let vw = layout.cell_w * 5.0;
        text(&mut layers.overlay_fg, cache, sl.x + sl.w - vw, ly, &tb.value_text[k], if active { fg } else { muted }, false, vw);
        let bar = Rect { x: sl.x + label_w, y: (sl.y + sl.h / 2.0 - 5.0 * s).round(), w: sl.w - label_w - vw - layout.cell_w * 1.5, h: (10.0 * s).round() };
        let stops = &tb.stops[k];
        if !stops.is_empty() {
            let seg = bar.w / stops.len() as f32;
            for (j, c) in stops.iter().enumerate() {
                rect(&mut layers.overlay_bg, Rect { x: bar.x + seg * j as f32, y: bar.y, w: seg + 1.0, h: bar.h }, *c);
            }
        }
        outline(&mut layers.overlay_bg, bar, mix(panel, fg, 0.2), 1.0);
        let tx = bar.x + bar.w * tb.values[k].clamp(0.0, 1.0);
        let knob = Rect { x: (tx - 5.0 * s).round(), y: bar.y - (4.0 * s).round(), w: (10.0 * s).round(), h: bar.h + (8.0 * s).round() };
        rrect(&mut layers.overlay_fg, knob.inset(-1.5 * s, -1.5 * s), if active { accent } else { [0.0, 0.0, 0.0, 0.6] }, (5.0 * s).round());
        rrect(&mut layers.overlay_fg, knob, [1.0, 1.0, 1.0, 1.0], (4.0 * s).round());
    }

    // A small sample in the theme being edited.
    let c = |i: usize| tb.chips.get(i).copied().unwrap_or(fg);
    let (bg, tfg, cursor, sel, _bar, acc) = (c(0), c(1), c(2), c(3), c(4), c(5));
    let ansi = |i: usize| c(6 + i);
    rrect(&mut layers.overlay_bg, r.preview, bg, (8.0 * s).round());
    let px = r.preview.x + (10.0 * s).round();
    let mut py = r.preview.y + (6.0 * s).round();
    let cw = layout.cell_w;
    let line = |layers: &mut Layers, cache: &mut GlyphCache, y: f32, parts: &[(&str, Rgba, bool)]| {
        let mut x = px;
        for (t, color, bold) in parts {
            x += text(&mut layers.overlay_fg, cache, x, y, t, *color, *bold, r.preview.x + r.preview.w - x);
        }
        x
    };
    line(layers, cache, py, &[("~/src/app ", ansi(4), false), ("main ", ansi(5), false), ("❯ ", ansi(2), true), ("cargo test", tfg, false)]);
    py += ch;
    line(layers, cache, py, &[("warning", ansi(3), true), (": unused variable ", tfg, false), ("`tab`", ansi(6), false)]);
    py += ch;
    line(layers, cache, py, &[("error[E0425]", ansi(1), true), (": cannot find ", tfg, false), ("slot", ansi(9), false)]);
    py += ch;
    let x = line(layers, cache, py, &[("test result: ", tfg, false), ("ok", ansi(2), false), (". 104 passed ", tfg, false)]);
    rect(&mut layers.overlay_bg, Rect { x, y: py, w: cw * 8.0, h: ch }, sel);
    text(&mut layers.overlay_fg, cache, x, py, "selected", tfg, false, cw * 8.0);
    rect(&mut layers.overlay_fg, Rect { x: x + cw * 9.0, y: py, w: cw, h: ch }, cursor);
    let tag = Rect { x: r.preview.x + r.preview.w - cw * 9.0, y: r.preview.y + (6.0 * s).round(), w: cw * 8.0, h: ch };
    rrect(&mut layers.overlay_bg, tag, mix(bg, acc, 0.3), (4.0 * s).round());
    text(&mut layers.overlay_fg, cache, tag.x + cw, tag.y, "accent", acc, false, tag.w);

    // Keys for whatever has focus.
    for (i, l) in tb.hints.lines().enumerate() {
        text(&mut layers.overlay_fg, cache, r.footer.x, r.footer.y + ch * 0.2 + ch * i as f32, l, faint, false, r.footer.w);
    }
}

fn paint_toast(layers: &mut Layers, cache: &mut GlyphCache, palette: &Palette, layout: &Layout, msg: &str, alpha: f32) {
    let s = layout.scale;
    let fg = palette.foreground;
    let panel = mix(palette.chrome, fg, 0.08);
    let pad = (16.0 * s).round();
    let w = (text_width(cache, msg) + pad * 2.0).min(layout.width - 40.0 * s);
    let h = (layout.cell_h * 2.0).round();
    let bottom = if layout.status.h > 0.0 { layout.status.y } else { layout.height };
    let rise = (1.0 - alpha) * 8.0 * s;
    let r = Rect { x: ((layout.width - w) / 2.0).round(), y: (bottom - h - 16.0 * s + rise).round(), w: w.round(), h };
    glow(&mut layers.overlay_bg, r.inset(-12.0 * s, -12.0 * s), [0.0, 0.0, 0.0, 0.35 * alpha], 12.0 * s);
    rrect(&mut layers.overlay_bg, r.inset(-1.0, -1.0), with_alpha(mix(panel, palette.accent, 0.4), alpha), h / 2.0 + 1.0);
    rrect(&mut layers.overlay_bg, r, with_alpha(panel, alpha), h / 2.0);
    text(&mut layers.overlay_fg, cache, r.x + pad, text_y(r, layout.cell_h), msg, with_alpha(fg, alpha), false, r.w - 2.0 * pad);
}

#[cfg(test)]
mod chrome_tests {
    use super::*;

    fn layout(width: f32, scale: f32, cell_w: f32, side_cols: usize) -> Layout {
        let m = CellMetrics { width: cell_w, height: cell_w * 2.0, baseline: cell_w * 1.5, font_px: cell_w * 1.6 };
        Layout::new(width, 1040.0, &m, 12.0, true, scale, side_cols)
    }

    #[test]
    fn a_side_panel_line_has_the_cells_that_fit() {
        assert_eq!(layout(1280.0, 1.0, 7.0, 52).side_cols(), 52);
        // Kept to half the window: 480 - 2 * 21 is 39.8 cells.
        assert_eq!(layout(960.0, 1.5, 11.0, 52).side_cols(), 39);
        assert_eq!(layout(960.0, 1.5, 11.0, 0).side_cols(), 0);
        // As many lines as it says are laid out.
        let l = layout(1280.0, 1.0, 7.0, 52);
        let line = SideItem::Line { spans: Vec::new(), indent: 0, clickable: false };
        let shown = |n| l.side_panel_items(&SidePanelView { items: vec![line.clone(); n], ..Default::default() }).iter().filter(|(_, h)| matches!(h, SideHit::Row(_))).count();
        assert_eq!((shown(l.side_rows()), shown(l.side_rows() + 9)), (l.side_rows(), l.side_rows()));
    }

    #[test]
    fn side_panel_tabs_leave_the_close_button_free() {
        let labels = ["Agents", "Git", "CI", "Runners", "a32", "Vault"].map(String::from);
        for scale in [1.0, 1.25, 1.5] {
            for cols in 30..=60 {
                for active in 0..labels.len() {
                    let at = format!("{cols} columns at {scale}, tab {active}");
                    let l = layout(2560.0, scale, (7.0 * scale).round(), cols);
                    let view = SidePanelView { tabs: labels.to_vec(), active, ..Default::default() };
                    let items = l.side_panel_items(&view);
                    let close = items[0].0;
                    assert_eq!(items[0].1, SideHit::Close, "{at}: it goes first");
                    for (i, (tab, hit)) in items[1..].iter().enumerate() {
                        assert_eq!(*hit, SideHit::Tab(i));
                        assert!(tab.w >= 3.0 * l.cell_w && tab.x + tab.w <= close.x, "{at}: {i} at {tab:?}, {close:?}");
                        assert!(i == 0 || tab.x >= items[i].0.x + items[i].0.w, "{at}: {i} covers the one before");
                    }
                    let head = l.side_head(&view);
                    assert_eq!(head.tabs[active].1, labels[active], "{at}");
                    assert!(cols < 52 || head.tabs.iter().zip(&labels).all(|((_, shown), label)| shown == label), "{at}");
                }
            }
        }
        // The smallest window: what doesn't fit is cut off.
        let view = SidePanelView { tabs: labels.to_vec(), active: 5, ..Default::default() };
        let head = layout(420.0, 1.0, 9.0, 52).side_head(&view);
        assert!(head.tabs.iter().all(|(tab, _)| tab.w >= 0.0 && tab.x + tab.w <= head.close.x));
        // With all the room there is they stand apart, as drawn.
        let l = layout(2560.0, 1.0, 7.0, 60);
        let tabs = l.side_head(&view).tabs;
        assert_eq!((tabs[0].0.w, tabs[1].0.x - tabs[0].0.x), (8.0 * 7.0, 8.0 * 7.0 + 4.0));
    }

    #[test]
    fn the_search_lies_over_the_side_panel() {
        let l = layout(1280.0, 1.0, 7.0, 52);
        let x = l.side.x + l.side.w / 2.0;
        let covered = |history, y: f32| l.search_covers(history, x, l.side.y + y);
        assert!(covered(false, 20.0) && !covered(false, 300.0) && !l.search_covers(false, 100.0, l.side.y + 20.0));
        assert!(covered(true, 20.0) && covered(true, 300.0) && !covered(true, -20.0));
    }

    #[test]
    fn wide_characters_take_two_cells() {
        assert_eq!(["abc", "移行", "Жё", "✳ ⎇ ● …", "ｶﾞ", "✨"].map(cells), [3, 4, 2, 7, 2, 2]);
        assert_eq!([0, 1, 2, 3, 4, 9].map(|n| fit_cells("移a行", n)), ["", "", "移", "移a", "移a", "移a行"]);
        assert_eq!([0, 1, 4, 5].map(|n| shorten("移a行", n).into_owned()), ["", "…", "移a…", "移a行"]);
        assert_eq!([3, 4].map(|n| shorten("abcd", n).into_owned()), ["ab…", "abcd"]);

        let mut cache = GlyphCache::new(&["JetBrains Mono".into()], 16.0, 1.2);
        let cw = cache.metrics.width;
        let mut drawn = |s: &str, max: f32| {
            let mut out = Vec::new();
            let w = text(&mut out, &mut cache, 0.0, 0.0, s, [1.0; 4], false, max * cw);
            (w / cw, out.last().map_or(0.0, |i| (i.pos[0] / cw).floor()))
        };
        // The last glyph starts after the wide ones.
        assert_eq!(drawn("ЖЖx", 9.0), (3.0, 2.0));
        assert_eq!(drawn("移行x", 9.0), (5.0, 4.0));
        assert_eq!(drawn("移行x", 4.0), (3.0, 2.0));
        assert_eq!(text_width(&cache, "移行x"), 5.0 * cw);
    }

    /// A bar in the default window, with two sessions that want you or none.
    #[test]
    fn the_status_bar_keeps_room_for_what_claude_does() {
        let text = |t: &str| Segment::Text { text: t.into(), warn: false };
        let badge = |t: &str| Segment::Badge { text: t.into(), color: [1.0; 4] };
        let meter = |l: &str, t: &str| Segment::Meter { label: l.into(), value: 0.5, text: t.into() };
        let mut status = StatusView {
            badge: Some(("✳ Opus 5.6 · medium · Edit app.rs · 1 agent · $0.42 · 37% ctx".into(), [1.0; 4])),
            right: vec![
                badge("⎇ payments feature/retry"), badge("#1234 ✗ 1 failing"), text("12 procs · 1.2G"), meter("CPU", " 23%"), meter("RAM", "13.1G/32.0G"),
                text("WSL 3.2G"), text("pane 1/2 · 80×40"), badge("week 41%"), badge("2 need you · 1 done"), badge("◐ nterm"),
            ],
            spare: vec![5, 2, 6, 4, 3, 7, 0],
            ..Default::default()
        };
        let shown = |status: &StatusView, width: f32| {
            let l = layout(width, 1.0, 7.0, 0);
            let names = l.status_right(status).into_iter().map(|s| match s {
                Segment::Text { text, .. } | Segment::Badge { text, .. } => text.clone(),
                Segment::Meter { label, .. } => label.clone(),
            });
            names.rev().collect::<Vec<_>>()
        };
        assert_eq!(shown(&status, 2000.0).len(), 10, "room for all");
        // The least useful go first, and only as many as it takes.
        assert_eq!(shown(&status, 1280.0), ["⎇ payments feature/retry", "#1234 ✗ 1 failing", "CPU", "RAM", "week 41%", "2 need you · 1 done", "◐ nterm"]);
        assert_eq!(shown(&status, 900.0), ["⎇ payments feature/retry", "#1234 ✗ 1 failing", "2 need you · 1 done", "◐ nterm"]);
        // What isn't spare stays however small it is.
        assert_eq!(shown(&status, 400.0), ["#1234 ✗ 1 failing", "2 need you · 1 done", "◐ nterm"]);
        // A key combination takes its room for as long as it shows.
        status.keys = Some("Ctrl+Shift+S".into());
        assert_eq!(shown(&status, 1280.0), ["⎇ payments feature/retry", "#1234 ✗ 1 failing", "CPU", "week 41%", "2 need you · 1 done", "◐ nterm"]);
        status.keys = None;
        // Without a badge on the left, nothing goes.
        status.badge = None;
        assert_eq!(shown(&status, 700.0).len(), 10);
    }
}

#[cfg(test)]
mod block_tests {
    use super::block_element;

    #[test]
    fn block_elements_fill_the_cell() {
        assert_eq!(block_element('█'), Some(vec![(0.0, 0.0, 1.0, 1.0, 1.0)]));
        assert_eq!(block_element('▄'), Some(vec![(0.0, 0.5, 1.0, 0.5, 1.0)]));
        assert_eq!(block_element('▌'), Some(vec![(0.0, 0.0, 0.5, 1.0, 1.0)]));
        assert_eq!(block_element('░'), Some(vec![(0.0, 0.0, 1.0, 1.0, 0.25)]));
        assert_eq!(block_element('▟').map(|v| v.len()), Some(3));
        assert_eq!(block_element('a'), None);
        assert_eq!(block_element('─'), None);
        // Every one of the 32 is covered and stays inside the cell.
        for u in 0x2580..=0x259F {
            for (x, y, w, h, a) in block_element(char::from_u32(u).unwrap()).unwrap() {
                assert!(x >= 0.0 && y >= 0.0 && x + w <= 1.0 && y + h <= 1.0 && a > 0.0 && w > 0.0 && h > 0.0, "{u:x}");
            }
        }
    }
}

/// Passing over untouched blanks must not change a frame: each screen is painted with
/// and without it, and every instance handed to the GPU compared.
#[cfg(test)]
mod grid_tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::index::Side;
    use alacritty_terminal::selection::{Selection, SelectionType};
    use alacritty_terminal::term::Config;
    use alacritty_terminal::term::test::TermSize;
    use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};

    const COLS: usize = 40;
    const LINES: usize = 10;

    /// Everything that can put something on a space, and text to go with it.
    const SCREEN: &str = "\x1b[31mred\x1b[0m plain \x1b[1mbold\x1b[0m \x1b[3mitalic\x1b[0m \x1b[2mdim  dim\x1b[0m\r\n\
        \x1b[7m   \x1b[0m inverse  \x1b[2;7m  \x1b[0m\r\n\
        \x1b[4m   \x1b[0m under \x1b[21m   \x1b[0m double \x1b[9m   \x1b[0m struck\r\n\
        \x1b[41m   \x1b[0m bg \x1b[48;2;1;2;3m  \x1b[0m \x1b[44m\x1b[K\x1b[0m\r\n\
        \u{4f60}\u{597d} wide  \u{1f600} x\r\n\
        \x1b[8m hidden \x1b[0m \u{2588}\u{2591} blocks\r\n";

    fn term(text: &str) -> Term<VoidListener> {
        let mut term = Term::new(Config::default(), &TermSize::new(COLS, LINES), VoidListener);
        Processor::<StdSyncHandler>::new().advance(&mut term, text.as_bytes());
        term
    }

    fn at(line: i32, col: usize) -> Point {
        Point::new(Line(line), Column(col))
    }

    fn painted<const SKIP: bool>(term: &Term<VoidListener>, cursor: CursorView, focused: bool, link: Option<(Point, Point)>, search: Option<&SearchView<'_>>) -> Vec<u8> {
        let mut cache = GlyphCache::new(&["JetBrains Mono".to_string()], 16.0, 1.3);
        let palette = Palette::from_theme(&nterm_config::Config::default().theme.resolve());
        let layout = Layout::new(600.0, 400.0, &cache.metrics, 8.0, true, 1.0, 0);
        let mut layers = Layers::default();
        let area = GridArea { origin: layout.grid, lines: LINES };
        paint_grid::<_, SKIP>(&mut layers, &mut cache, &palette, &layout, area, term, cursor, focused, link, search);
        let mut out = Vec::new();
        // The layers' sizes too, so an instance can't move between them unnoticed.
        out.extend((layers.grid_bg.len() as u64).to_le_bytes());
        out.extend((layers.grid_fg.len() as u64).to_le_bytes());
        out.extend_from_slice(bytemuck::cast_slice(&layers.grid_bg));
        out.extend_from_slice(bytemuck::cast_slice(&layers.grid_fg));
        out
    }

    /// Paints both ways, checks they agree, and returns the frame.
    #[track_caller]
    fn same(term: &Term<VoidListener>, cursor: CursorView, focused: bool, link: Option<(Point, Point)>, search: Option<&SearchView<'_>>) -> Vec<u8> {
        let fast = painted::<true>(term, cursor, focused, link, search);
        assert!(fast == painted::<false>(term, cursor, focused, link, search), "skipping blanks changed the frame");
        fast
    }

    #[track_caller]
    fn same_plain(term: &Term<VoidListener>) -> Vec<u8> {
        same(term, CursorView::default(), true, None, None)
    }

    #[test]
    fn colors_attributes_and_wide_characters() {
        same_plain(&term(""));
        same_plain(&term(SCREEN));
        // Inverse, underlined and colored blanks do draw something.
        let empty = same_plain(&term("\x1b[?25l")).len();
        for blanks in ["\x1b[7m   ", "\x1b[4m   ", "\x1b[9m   ", "\x1b[41m   "] {
            assert!(same_plain(&term(&format!("\x1b[?25l{blanks}"))).len() > empty, "{blanks:?}");
        }
    }

    /// OSC 11 changes what the default background is; blanks printed on the old one
    /// follow it, and a cell explicitly in the theme's old color no longer matches it.
    #[test]
    fn a_changed_background() {
        same_plain(&term(&format!("{SCREEN}\x1b]11;#204060\x07 after  it")));
        same_plain(&term(&format!("\x1b]11;#204060\x07{SCREEN}")));
        same_plain(&term(&format!("{SCREEN}\x1b]10;#ffffff\x07\x1b]12;#00ff00\x07 ")));
    }

    #[test]
    fn the_cursor_on_a_blank() {
        // Left on an untouched cell: block, underline, beam, hidden.
        for shape in ["", "\x1b[2 q", "\x1b[4 q", "\x1b[6 q", "\x1b[?25l"] {
            let t = term(&format!("{SCREEN}{shape}\x1b[9;20H"));
            for focused in [true, false] {
                same(&t, CursorView::default(), focused, None, None);
                same(&t, CursorView { alpha: 0.3, ..Default::default() }, focused, None, None);
                same(&t, CursorView { glide: Some((3.4, 2.5)), ..Default::default() }, focused, None, None);
            }
        }
        // The resting block is drawn by its cell, so that blank can't be passed over.
        let shown = same_plain(&term("\x1b[9;20H"));
        assert!(shown.len() > same_plain(&term("\x1b[?25l\x1b[9;20H")).len());
    }

    #[test]
    fn selected_blanks() {
        for kind in [SelectionType::Simple, SelectionType::Block, SelectionType::Lines] {
            let mut t = term(SCREEN);
            let before = same_plain(&t);
            let mut sel = Selection::new(kind, at(6, 5), Side::Left);
            sel.update(at(8, 30), Side::Right);
            t.selection = Some(sel);
            assert!(same_plain(&t).len() > before.len(), "the selected blanks don't show");
        }
    }

    #[test]
    fn matches_and_links_on_blanks() {
        let t = term(SCREEN);
        let before = same_plain(&t);
        let mut search = SearchView {
            query: "  ",
            history_mode: false,
            status: String::new(),
            matches: vec![(at(7, 3), at(7, 9)), (at(8, 0), at(8, 4))],
            current: Some((at(8, 0), at(8, 4))),
            results: Vec::new(),
            selected: 0,
            context: Vec::new(),
        };
        assert!(same(&t, CursorView::default(), true, None, Some(&search)).len() > before.len());
        search.history_mode = true;
        same(&t, CursorView::default(), true, None, Some(&search));
        // A hovered link is underlined, its spaces included.
        assert!(same(&t, CursorView::default(), true, Some((at(7, 2), at(8, 3))), None).len() > before.len());
    }

    #[test]
    fn scrolled_back() {
        let mut t = term(&format!("{SCREEN}{SCREEN}{SCREEN}"));
        t.scroll_display(alacritty_terminal::grid::Scroll::Delta(7));
        same_plain(&t);
    }
}
