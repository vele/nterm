//! Gives back the room that rows keep after a change of width.
//!
//! alacritty_terminal widens a row the way a `Vec` grows, which reserves twice the old
//! width even for one more column, and a narrowed row keeps all the room it had. The
//! history stays that big for good: up to twice the memory of a pane that always had its
//! width. A copy of a row has exactly the room it needs, so once the width has settled
//! every row is replaced by its copy, a slice at a time.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::Column;
use alacritty_terminal::term::{Term, TermMode};

use crate::Pane;

/// How long the width must stay the same before the rows are copied.
pub(crate) const SETTLED: Duration = Duration::from_secs(1);
/// Cells to copy with the terminal locked: a few milliseconds' worth. A full pane of
/// 214 columns and 10,000 lines takes five slices.
pub(crate) const SLICE: usize = 500_000;

/// What came of a slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slice {
    /// Nothing yet: a full-screen program is running, and the history is out of reach
    /// until it ends.
    Waiting,
    /// There are more rows to copy.
    More,
    Done,
}

/// The copying of one pane's rows, over as many slices as it takes. Good for one width:
/// after another change, start with a new one. If the history is cleared meanwhile, up to
/// a thousand spare rows the terminal keeps are out of reach and stay as they are.
#[derive(Debug, Default)]
pub struct RowCopier {
    /// Where the cells of the copied rows are. Between slices, output moves rows up and
    /// uses the oldest again at the bottom, so a row's line doesn't tell whether it's
    /// done; its address does. A row allocated later at an address freed meanwhile is no
    /// larger than it needs to be either, as only a change of width makes them so.
    copied: HashSet<usize>,
    /// Where the last slice stopped, counted from the oldest line.
    next: usize,
}

impl RowCopier {
    /// Copy rows with up to `cells` cells in all (but at least one row).
    pub fn slice<T: EventListener>(&mut self, term: &mut Term<T>, cells: usize) -> Slice {
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return Slice::Waiting;
        }
        let grid = term.grid_mut();
        let (top, count) = (grid.topmost_line(), grid.total_lines());
        let mut left = (cells / grid.columns()).max(1);
        // Once around, from where the last slice stopped: after output there are rows to
        // copy above that line too.
        for i in 0..count {
            let at = (self.next + i) % count;
            let line = top + at;
            if self.copied.contains(&address(&grid[line][Column(0)])) {
                continue;
            }
            if left == 0 {
                self.next = at;
                return Slice::More;
            }
            left -= 1;
            let row = grid[line].clone();
            self.copied.insert(address(&row[Column(0)]));
            grid[line] = row;
        }
        Slice::Done
    }
}

fn address<T>(cell: &T) -> usize {
    std::ptr::from_ref(cell) as usize
}

/// Copy a slice of the first of `panes` whose width has settled and that has rows to
/// copy, so at most one terminal is held up at a time. False if there was none.
pub fn copy_rows<'a>(panes: impl IntoIterator<Item = &'a mut Pane>, now: Instant) -> bool {
    panes.into_iter().any(|pane| pane.copy_rows(now))
}
