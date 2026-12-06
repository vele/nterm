//! Finding the hyperlink under the mouse: OSC 8 links first, then URLs in the text,
//! following lines that wrap.

use alacritty_terminal::Term;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub start: Point,
    pub end: Point,
    pub url: String,
}

const SCHEMES: [&str; 2] = ["https://", "http://"];

pub fn link_at<T: EventListener>(term: &Term<T>, point: Point) -> Option<Link> {
    let grid = term.grid();
    let cols = grid.columns();
    if point.line < grid.topmost_line() || point.line > grid.bottommost_line() || point.column.0 >= cols {
        return None;
    }

    // OSC 8: extend across neighbouring cells with the same link.
    if let Some(link) = grid[point].hyperlink() {
        let same = |p: Point| grid[p].hyperlink().is_some_and(|h| h == link);
        let mut start = point;
        while start.column.0 > 0 && same(Point::new(start.line, start.column - 1)) {
            start.column -= 1;
        }
        let mut end = point;
        while end.column.0 + 1 < cols && same(Point::new(end.line, end.column + 1)) {
            end.column += 1;
        }
        return Some(Link { start, end, url: link.uri().to_string() });
    }

    // The logical line: rows joined while the row above ends in a soft wrap.
    let wraps = |line: Line| grid[Point::new(line, Column(cols - 1))].flags.contains(Flags::WRAPLINE);
    let mut first = point.line;
    while first > grid.topmost_line() && wraps(first - 1) {
        first -= 1;
    }
    let mut last = point.line;
    while last < grid.bottommost_line() && wraps(last) {
        last += 1;
    }
    let mut cells: Vec<(Point, char)> = Vec::new();
    let mut line = first;
    while line <= last {
        for c in 0..cols {
            let p = Point::new(line, Column(c));
            let cell = &grid[p];
            if !cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                cells.push((p, cell.c));
            }
        }
        line += 1;
    }
    let text: Vec<char> = cells.iter().map(|&(_, c)| c).collect();
    let (s, e) = find_urls(&text).into_iter().find(|&(s, e)| cells[s].0 <= point && point <= cells[e].0)?;
    Some(Link { start: cells[s].0, end: cells[e].0, url: text[s..=e].iter().collect() })
}

/// URL spans in `text`, as inclusive char index ranges.
pub fn find_urls(text: &[char]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let Some(scheme) = SCHEMES.iter().find(|s| starts_with(&text[i..], s)) else {
            i += 1;
            continue;
        };
        let start = i;
        let mut end = i + scheme.chars().count();
        while end < text.len() && is_url_char(text[end]) {
            end += 1;
        }
        // Trailing punctuation is usually prose, and a closing paren only belongs to the
        // URL when it opened one.
        while end > start {
            let c = text[end - 1];
            let opens = text[start..end].iter().filter(|&&c| c == '(').count();
            let closes = text[start..end].iter().filter(|&&c| c == ')').count();
            if ".,;:!?'\"".contains(c) || (c == ')' && closes > opens) || c == ']' || c == '}' {
                end -= 1;
            } else {
                break;
            }
        }
        if end - start > scheme.chars().count() {
            out.push((start, end - 1));
        }
        i = end.max(i + 1);
    }
    out
}

fn starts_with(text: &[char], prefix: &str) -> bool {
    let n = prefix.chars().count();
    text.len() >= n && text[..n].iter().copied().eq(prefix.chars())
}

fn is_url_char(c: char) -> bool {
    !c.is_whitespace() && !c.is_control() && !"<>\"`{}|\\^".contains(c) && c != '\u{0}'
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::term::test::TermSize;
    use alacritty_terminal::vte::ansi::Processor;

    fn urls(s: &str) -> Vec<String> {
        let chars: Vec<char> = s.chars().collect();
        find_urls(&chars).into_iter().map(|(a, b)| chars[a..=b].iter().collect()).collect()
    }

    #[test]
    fn finds_urls_in_prose() {
        assert_eq!(urls("see https://github.com/vele/nterm."), ["https://github.com/vele/nterm"]);
        assert_eq!(urls("(docs: https://en.wikipedia.org/wiki/Rust_(programming_language))"), ["https://en.wikipedia.org/wiki/Rust_(programming_language)"]);
        assert_eq!(urls("a http://x.io/a?b=1&c=2, b file:///tmp/x"), ["http://x.io/a?b=1&c=2"]);
        assert!(urls("https:// nothing").is_empty());
    }

    fn term(cols: usize, bytes: &[u8]) -> Term<VoidListener> {
        let mut t = Term::new(Config::default(), &TermSize::new(cols, 5), VoidListener);
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new().advance(&mut t, bytes);
        t
    }

    #[test]
    fn follows_wrapped_lines() {
        let t = term(20, b"go to https://example.com/a/long/path now");
        let link = link_at(&t, Point::new(Line(1), Column(3))).unwrap();
        assert_eq!(link.url, "https://example.com/a/long/path");
        assert_eq!(link.start, Point::new(Line(0), Column(6)));
        assert_eq!(link.end, Point::new(Line(1), Column(16)));
        assert!(link_at(&t, Point::new(Line(0), Column(1))).is_none());
    }

    #[test]
    fn osc8_hyperlinks() {
        let t = term(40, b"\x1b]8;;https://nterm.dev\x1b\\click me\x1b]8;;\x1b\\ plain");
        let link = link_at(&t, Point::new(Line(0), Column(2))).unwrap();
        assert_eq!(link.url, "https://nterm.dev");
        assert_eq!((link.start.column.0, link.end.column.0), (0, 7));
        assert!(link_at(&t, Point::new(Line(0), Column(10))).is_none());
    }
}
