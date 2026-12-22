//! Copying a pane's rows after a change of width: the memory it gives back, counted by an
//! allocator of our own, and that nothing else about the terminal changes.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell as Counter;

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
use nterm_term::rows::{RowCopier, Slice};

/// Counts the bytes each thread holds; tests run side by side, each on its own.
struct Counting;

thread_local! {
    static HELD: Counter<isize> = const { Counter::new(0) };
}

fn count(bytes: isize) {
    let _ = HELD.try_with(|h| h.set(h.get() + bytes));
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as isize);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(-(layout.size() as isize));
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size as isize - layout.size() as isize);
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const LINES: usize = 40;

struct Pane {
    term: Term<VoidListener>,
    parser: Processor<StdSyncHandler>,
}

impl Pane {
    fn new(cols: usize, history: usize) -> Self {
        let config = Config { scrolling_history: history, ..Default::default() };
        Self { term: Term::new(config, &TermSize::new(cols, LINES), VoidListener), parser: Processor::new() }
    }

    fn print(&mut self, text: &str) {
        self.parser.advance(&mut self.term, text.as_bytes());
    }

    fn print_lines(&mut self, numbers: std::ops::Range<usize>) {
        for i in numbers {
            self.print(&line(i));
        }
    }

    fn resize(&mut self, cols: usize) {
        self.term.resize(TermSize::new(cols, LINES));
    }

    /// Copy all rows, `cells` at a time, with `between` in between; how many slices it took.
    fn copy_rows(&mut self, cells: usize, mut between: impl FnMut(&mut Pane, usize)) -> usize {
        let mut copier = RowCopier::default();
        for slices in 1..10_000 {
            match copier.slice(&mut self.term, cells) {
                Slice::Done => return slices,
                Slice::More => between(self, slices),
                Slice::Waiting => panic!("no full-screen program runs"),
            }
        }
        panic!("never done");
    }

    /// How much more memory the rows hold than they need, compared with what they need.
    fn excess(&mut self) -> f64 {
        let before = HELD.get();
        let exact = self.term.grid().clone();
        let exact_size = HELD.get() - before;
        drop(exact);
        self.copy_rows(usize::MAX, |_, _| {});
        (before - HELD.get()) as f64 / exact_size as f64
    }

    /// Everything on screen and in the history.
    fn cells(&self) -> Vec<Vec<Cell>> {
        let grid = self.term.grid();
        let lines = self.term.topmost_line().0..=self.term.bottommost_line().0;
        lines.map(|l| (0..grid.columns()).map(|c| grid[Line(l)][Column(c)].clone()).collect()).collect()
    }

    /// What isn't in the cells.
    fn rest(&self) -> impl PartialEq + std::fmt::Debug + use<> {
        let (term, grid) = (&self.term, self.term.grid());
        let cursor = (grid.cursor.point, grid.cursor.input_needs_wrap, grid.cursor.template.clone(), grid.saved_cursor.point, term.vi_mode_cursor.point);
        let selection = term.selection.as_ref().and_then(|s| s.to_range(term)).map(|r| (r.start, r.end));
        (term.history_size(), grid.display_offset(), cursor, selection, term.selection_to_string(), *term.mode())
    }
}

/// Output with everything a cell can hold: colors, attributes, links, accents, wide
/// characters, a colored empty rest of a line, and lines that wrap.
fn line(i: usize) -> String {
    match i % 6 {
        0 => format!("\x1b[38;2;217;119;87m●\x1b[0m line {i}, \x1b[1;3mbold\x1b[0m and plain\r\n"),
        1 => format!("\x1b]8;id={i};https://example.com/{i}\x1b\\a link\x1b]8;;\x1b\\ e\u{301} 漢字 {i}\r\n"),
        2 => format!("\x1b[4:3m\x1b[58:2::{}:0:0mcurly {i}\x1b[0m\r\n", i % 256),
        3 => format!("\x1b[44m{i}\x1b[K\x1b[0m\r\n"),
        4 => format!("{i} {}\r\n", "wraps ".repeat(60)),
        _ => "\r\n".into(),
    }
}

#[test]
fn a_pane_that_was_resized_costs_what_any_other_does() {
    assert_eq!(size_of::<Cell>(), 24, "the README says what a line of history costs");
    let print = |pane: &mut Pane| (0..3000).for_each(|i| pane.print(&format!("line {i} of some \x1b[1mordinary\x1b[0m output\r\n")));
    for widths in [&[214, 215][..], &[214, 362, 214], &[120, 121], &[214, 120]] {
        let cols = *widths.last().unwrap();
        let mut pane = Pane::new(cols, 2000);
        let start = HELD.get();
        print(&mut pane);
        let never_resized = HELD.get() - start;
        drop(pane);

        let mut pane = Pane::new(widths[0], 2000);
        let start = HELD.get();
        print(&mut pane);
        widths[1..].iter().for_each(|&w| pane.resize(w));
        let before = HELD.get() - start;
        assert!(before > never_resized * 3 / 2, "{widths:?}: {before} bytes instead of {never_resized}");
        pane.copy_rows(100_000, |_, _| {});
        let after = HELD.get() - start;
        assert!(after < never_resized * 102 / 100, "{widths:?}: {after} bytes instead of {never_resized}");
        // It stays that way when all of the history is replaced.
        print(&mut pane);
        assert!(HELD.get() - start < never_resized * 102 / 100, "{widths:?}");
    }
}

#[test]
fn copying_rows_changes_nothing_you_can_see() {
    for widths in [&[90, 91][..], &[90, 200, 90], &[200, 90]] {
        let mut pane = Pane::new(widths[0], 1500);
        pane.print_lines(0..2000);
        pane.print("\x1b7 and a prompt \x1b[33m$ ");
        widths[1..].iter().for_each(|&w| pane.resize(w));
        // Scrolled up, with text selected.
        pane.term.scroll_display(Scroll::Delta(700));
        let mut selection = Selection::new(SelectionType::Simple, Point::new(Line(-690), Column(0)), Side::Left);
        selection.update(Point::new(Line(-670), Column(20)), Side::Right);
        pane.term.selection = Some(selection);
        pane.term.vi_mode_cursor.point = Point::new(Line(-685), Column(4));

        let (cells, rest) = (pane.cells(), pane.rest());
        for flag in [Flags::BOLD, Flags::UNDERCURL, Flags::WIDE_CHAR, Flags::WRAPLINE] {
            assert!(cells.iter().flatten().any(|c| c.flags.contains(flag)), "{flag:?}");
        }
        assert!(cells.iter().flatten().any(|c| c.hyperlink().is_some()));
        assert!(cells.iter().flatten().any(|c| c.zerowidth().is_some()));
        assert!(pane.term.selection_to_string().is_some_and(|s| s.contains("a link")));

        assert!(pane.copy_rows(9_000, |_, _| {}) > 10);
        assert!(pane.cells() == cells, "{widths:?}");
        assert_eq!(pane.rest(), rest);
        assert_eq!(pane.excess(), 0.0, "{widths:?}");
    }
}

/// Compared with a terminal that got the same output and no copies, while lines scroll
/// into the history and out of it, move about the screen, and are cleared.
#[test]
fn output_between_slices_is_kept() {
    let history = 1000;
    // Room left in the history, and none.
    for start in [100, 2500] {
        // Lines after each slice; some come faster than the copying, 40 rows a slice.
        for speed in [0, 1, 7, 40, 90, 1500] {
            let new = || {
                let mut pane = Pane::new(60, history);
                pane.print_lines(0..start);
                pane.resize(100);
                pane
            };
            let (mut pane, mut twin) = (new(), new());
            let slices = pane.copy_rows(4_000, |pane, n| {
                let mut text: String = (0..speed).map(|i| line(n * 7919 + i)).collect();
                text += match n % 6 {
                    // A scroll region, and lines put in and taken out in the middle.
                    0 => "\x1b[5;20r\x1b[20;1H\r\nx\r\ny\x1b[r\x1b[40;1H",
                    1 => "\x1b[10;1H\x1b[3L\x1b[15;1H\x1b[2M\x1b[40;1H",
                    // Scrolling back down, and a prompt drawn again in place.
                    2 => "\x1b[H\x1b[2Ttop\x1b[40;1H",
                    3 => "\x1b[3A\x1b[2K* working\r\n\r\n> \r\n",
                    // A full-screen program that comes and goes.
                    4 => "\x1b[?1049hvim\x1b[?1049l",
                    // The history is cleared.
                    _ if n == 17 && speed == 7 => "\x1b[2J\x1b[3J\x1b[H",
                    _ => "",
                };
                pane.print(&text);
                twin.print(&text);
                assert_eq!(pane.rest(), twin.rest());
            });
            let what = format!("{start} lines, then {speed} a slice");
            assert!(slices > 2, "{what}: {slices} slices");
            // Copied rows that came around again aren't copied twice. (While there is room
            // in the history, rows are added a thousand at a time.)
            assert!(slices <= (history + LINES + 1000).div_ceil(40) + 1, "{what}: {slices} slices");
            assert!(pane.cells() == twin.cells(), "{what}");
            assert_eq!(pane.rest(), twin.rest(), "{what}");
            // No row was missed, wherever it had moved.
            assert_eq!(pane.excess(), 0.0, "{what}");
        }
    }
}

#[test]
fn a_full_screen_program_is_waited_for() {
    let new = || {
        let mut pane = Pane::new(100, 2000);
        pane.print_lines(0..3000);
        pane.print("\x1b[?1049h\x1b[Hvim");
        pane.resize(180);
        pane.resize(101);
        pane
    };
    let (mut pane, mut twin) = (new(), new());
    let mut copier = RowCopier::default();
    let held = HELD.get();
    assert_eq!(copier.slice(&mut pane.term, 50_000), Slice::Waiting);
    assert_eq!(HELD.get(), held);
    // It ends, for one slice, and another one runs before the rest.
    pane.print("\x1b[?1049l");
    assert_eq!(copier.slice(&mut pane.term, 50_000), Slice::More);
    pane.print("\x1b[?1049h");
    assert_eq!(copier.slice(&mut pane.term, 50_000), Slice::Waiting);
    pane.print("\x1b[?1049l");
    while copier.slice(&mut pane.term, 50_000) != Slice::Done {}
    twin.print("\x1b[?1049l\x1b[?1049h\x1b[?1049l");
    assert!(pane.cells() == twin.cells());
    assert_eq!(pane.rest(), twin.rest());
    assert_eq!(pane.excess(), 0.0);
    assert!(twin.excess() > 0.5, "or there was nothing to give back");
}
