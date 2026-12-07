//! Copy mode (Windows Terminal's mark mode, WezTerm's copy mode, tmux's copy mode):
//! a cursor you move with the keyboard through the screen and scrollback, selecting
//! as it goes, then copy.

use alacritty_terminal::Term;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    Left,
    Right,
    Up,
    Down,
    WordNext,
    WordPrev,
    WordEnd,
    LineStart,
    FirstNonBlank,
    LineEnd,
    PageUp,
    PageDown,
    HalfUp,
    HalfDown,
    Top,
    Bottom,
    PrevPrompt,
    NextPrompt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyMode {
    pub cursor: Point,
    /// Where the selection started, and its kind.
    pub anchor: Option<(Point, SelectionType)>,
}

impl CopyMode {
    /// Start at the terminal's cursor, or at the bottom of the screen when scrolled back.
    pub fn new<T: EventListener>(term: &Term<T>) -> Self {
        let grid = term.grid();
        let offset = grid.display_offset() as i32;
        let cursor = if offset == 0 {
            grid.cursor.point
        } else {
            Point::new(Line(grid.screen_lines() as i32 - 1 - offset), Column(0))
        };
        Self { cursor, anchor: None }
    }

    /// Start, stop, or change the kind of selection (v, V, Ctrl+V).
    pub fn toggle_selection<T: EventListener>(&mut self, term: &mut Term<T>, ty: SelectionType) {
        self.anchor = match self.anchor {
            Some((_, t)) if t == ty => None,
            Some((p, _)) => Some((p, ty)),
            None => Some((self.cursor, ty)),
        };
        self.apply(term);
    }

    /// Shift+arrows select as they move, like in a text editor.
    pub fn ensure_selection(&mut self) {
        if self.anchor.is_none() {
            self.anchor = Some((self.cursor, SelectionType::Simple));
        }
    }

    pub fn motion<T: EventListener>(&mut self, term: &mut Term<T>, m: Motion) {
        let grid = term.grid();
        let (top, bottom) = (grid.topmost_line(), grid.bottommost_line());
        let last = grid.last_column();
        let screen = grid.screen_lines() as i32;
        let c = self.cursor;
        self.cursor = match m {
            Motion::Left => Point::new(c.line, Column(c.column.0.saturating_sub(1))),
            Motion::Right => Point::new(c.line, Column((c.column.0 + 1).min(last.0))),
            Motion::Up => Point::new(Line(c.line.0 - 1).max(top), c.column),
            Motion::Down => Point::new(Line(c.line.0 + 1).min(bottom), c.column),
            Motion::PageUp => Point::new(Line((c.line.0 - screen).max(top.0)), c.column),
            Motion::PageDown => Point::new(Line((c.line.0 + screen).min(bottom.0)), c.column),
            Motion::HalfUp => Point::new(Line((c.line.0 - screen / 2).max(top.0)), c.column),
            Motion::HalfDown => Point::new(Line((c.line.0 + screen / 2).min(bottom.0)), c.column),
            Motion::Top => Point::new(top, Column(0)),
            Motion::Bottom => Point::new(bottom, Column(0)),
            Motion::LineStart => Point::new(c.line, Column(0)),
            Motion::FirstNonBlank => {
                let col = (0..=last.0).find(|&x| !is_blank(char_at(term, Point::new(c.line, Column(x))))).unwrap_or(0);
                Point::new(c.line, Column(col))
            }
            Motion::LineEnd => {
                let col = (0..=last.0).rev().find(|&x| !is_blank(char_at(term, Point::new(c.line, Column(x))))).unwrap_or(0);
                Point::new(c.line, Column(col))
            }
            Motion::WordNext => word_next(term, c),
            Motion::WordPrev => word_prev(term, c),
            Motion::WordEnd => word_end(term, c),
            Motion::PrevPrompt => {
                let found = (top.0..c.line.0).rev().map(Line).find(|&l| crate::marks::starts_prompt(term, l).is_some());
                found.map_or(c, |l| Point::new(l, Column(0)))
            }
            Motion::NextPrompt => {
                let found = (c.line.0 + 1..=bottom.0).map(Line).find(|&l| crate::marks::starts_prompt(term, l).is_some());
                found.map_or(c, |l| Point::new(l, Column(0)))
            }
        };
        self.apply(term);
    }

    /// Show the selection and keep the cursor on screen.
    pub fn apply<T: EventListener>(&self, term: &mut Term<T>) {
        term.selection = self.anchor.map(|(anchor, ty)| {
            let (a, b) = if self.cursor >= anchor { (Side::Left, Side::Right) } else { (Side::Right, Side::Left) };
            let mut sel = Selection::new(ty, anchor, a);
            sel.update(self.cursor, b);
            sel
        });
        let grid = term.grid();
        let offset = grid.display_offset() as i32;
        let first = -offset;
        let last = first + grid.screen_lines() as i32 - 1;
        let line = self.cursor.line.0;
        if line < first {
            term.scroll_display(Scroll::Delta(first - line));
        } else if line > last {
            term.scroll_display(Scroll::Delta(last - line));
        }
    }

    /// The text to copy: the selection, or the cursor's line without one.
    pub fn text<T: EventListener>(&self, term: &Term<T>) -> Option<String> {
        let text = match self.anchor {
            Some(_) => term.selection_to_string(),
            None => {
                let last = term.grid().last_column();
                Some(term.bounds_to_string(Point::new(self.cursor.line, Column(0)), Point::new(self.cursor.line, last)))
            }
        };
        text.map(|t| t.trim_end().to_string()).filter(|t| !t.is_empty())
    }

    /// Where to draw the cursor on a screen `lines` tall, if it's on it.
    pub fn screen_cursor<T: EventListener>(&self, term: &Term<T>, lines: usize) -> Option<(usize, usize)> {
        let row = self.cursor.line.0 + term.grid().display_offset() as i32;
        (row >= 0 && (row as usize) < lines).then_some((row as usize, self.cursor.column.0))
    }
}

fn char_at<T: EventListener>(term: &Term<T>, p: Point) -> char {
    term.grid()[p].c
}

fn is_blank(c: char) -> bool {
    c == ' ' || c == '\0' || c == '\t'
}

/// 0: blank, 1: word characters, 2: punctuation (vim's "small words").
fn class(c: char) -> u8 {
    if is_blank(c) {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

fn step<T: EventListener>(term: &Term<T>, p: Point, forward: bool) -> Option<Point> {
    let grid = term.grid();
    let last = grid.last_column();
    if forward {
        if p.column < last {
            Some(Point::new(p.line, p.column + 1))
        } else if p.line < grid.bottommost_line() {
            Some(Point::new(p.line + 1, Column(0)))
        } else {
            None
        }
    } else if p.column.0 > 0 {
        Some(Point::new(p.line, p.column - 1))
    } else if p.line > grid.topmost_line() {
        Some(Point::new(p.line - 1, last))
    } else {
        None
    }
}

fn word_next<T: EventListener>(term: &Term<T>, mut p: Point) -> Point {
    let start = class(char_at(term, p));
    while start != 0 && class(char_at(term, p)) == start {
        match step(term, p, true) {
            Some(n) => p = n,
            None => return p,
        }
    }
    while class(char_at(term, p)) == 0 {
        match step(term, p, true) {
            Some(n) => p = n,
            None => return p,
        }
    }
    p
}

fn word_prev<T: EventListener>(term: &Term<T>, mut p: Point) -> Point {
    let Some(mut q) = step(term, p, false) else { return p };
    while class(char_at(term, q)) == 0 {
        match step(term, q, false) {
            Some(n) => q = n,
            None => return q,
        }
    }
    let k = class(char_at(term, q));
    p = q;
    while let Some(n) = step(term, p, false) {
        if class(char_at(term, n)) != k {
            break;
        }
        p = n;
    }
    p
}

fn word_end<T: EventListener>(term: &Term<T>, p: Point) -> Point {
    let Some(mut q) = step(term, p, true) else { return p };
    while class(char_at(term, q)) == 0 {
        match step(term, q, true) {
            Some(n) => q = n,
            None => return q,
        }
    }
    let k = class(char_at(term, q));
    while let Some(n) = step(term, q, true) {
        if class(char_at(term, n)) != k {
            break;
        }
        q = n;
    }
    q
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::term::test::TermSize;
    use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};

    fn term(text: &str) -> Term<VoidListener> {
        let mut term = Term::new(Config::default(), &TermSize::new(30, 4), VoidListener);
        Processor::<StdSyncHandler>::new().advance(&mut term, text.replace('\n', "\r\n").as_bytes());
        term
    }

    #[test]
    fn moves_by_words_and_lines() {
        let mut t = term("cargo build --release\nerror: oops");
        let mut cm = CopyMode { cursor: Point::new(Line(0), Column(0)), anchor: None };
        cm.motion(&mut t, Motion::WordNext);
        assert_eq!(cm.cursor.column, Column(6));
        cm.motion(&mut t, Motion::WordNext);
        assert_eq!(cm.cursor.column, Column(12)); // "--"
        cm.motion(&mut t, Motion::WordEnd);
        assert_eq!(cm.cursor.column, Column(13));
        cm.motion(&mut t, Motion::WordPrev);
        assert_eq!(cm.cursor.column, Column(12));
        cm.motion(&mut t, Motion::LineEnd);
        assert_eq!(cm.cursor.column, Column(20));
        cm.motion(&mut t, Motion::Down);
        cm.motion(&mut t, Motion::LineStart);
        assert_eq!(cm.cursor, Point::new(Line(1), Column(0)));
    }

    #[test]
    fn selects_and_copies() {
        let mut t = term("cargo build --release\nerror: oops");
        let mut cm = CopyMode { cursor: Point::new(Line(0), Column(6)), anchor: None };
        assert_eq!(cm.text(&t).as_deref(), Some("cargo build --release"));
        cm.toggle_selection(&mut t, SelectionType::Simple);
        cm.motion(&mut t, Motion::WordEnd);
        assert_eq!(cm.text(&t).as_deref(), Some("build"));
        // Backwards from the anchor includes the anchor's cell.
        cm.motion(&mut t, Motion::LineStart);
        assert_eq!(cm.text(&t).as_deref(), Some("cargo b"));
        cm.toggle_selection(&mut t, SelectionType::Lines);
        cm.motion(&mut t, Motion::Down);
        assert_eq!(cm.text(&t).as_deref(), Some("cargo build --release\nerror: oops"));
        cm.toggle_selection(&mut t, SelectionType::Lines);
        assert!(t.selection.is_none());
    }
}
