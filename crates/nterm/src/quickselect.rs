//! Quick select (WezTerm's quick select, kitty's hints): label everything on screen
//! worth copying (URLs, file paths, git hashes, UUIDs, IP addresses, long numbers)
//! with a letter or two; typing a label picks it.

use std::sync::OnceLock;

use alacritty_terminal::Term;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags;
use regex::Regex;

/// Home row first, as WezTerm does.
const ALPHABET: &str = "asdfqwerzxcvjklmiuopghtybn";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Url,
    Path,
    Uuid,
    Ip,
    Hash,
    Number,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    pub start: Point,
    /// Inclusive.
    pub end: Point,
    pub text: String,
    pub kind: Kind,
    pub label: String,
}

/// What picking a hint does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Copy it (Shift+label: type it into the shell).
    Copy,
    /// Open the URL or file.
    Open,
}

pub struct QuickSelect {
    pub mode: Mode,
    pub hints: Vec<Hint>,
    /// The label letters typed so far.
    pub typed: String,
}

/// What a key did in quick select.
#[derive(Debug, PartialEq, Eq)]
pub enum Pick {
    /// Keep going (a prefix of some label).
    More,
    /// No label starts like this.
    Miss,
    Chosen(usize),
}

impl QuickSelect {
    pub fn type_char(&mut self, c: char) -> Pick {
        self.typed.push(c.to_ascii_lowercase());
        if let Some(i) = self.hints.iter().position(|h| h.label == self.typed) {
            return Pick::Chosen(i);
        }
        if self.hints.iter().any(|h| h.label.starts_with(&self.typed)) {
            Pick::More
        } else {
            self.typed.pop();
            Pick::Miss
        }
    }
}

fn patterns() -> &'static [(Kind, Regex)] {
    static P: OnceLock<Vec<(Kind, Regex)>> = OnceLock::new();
    P.get_or_init(|| {
        [
            (Kind::Uuid, r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b"),
            (Kind::Ip, r"\b(?:\d{1,3}\.){3}\d{1,3}(?::\d{1,5})?\b"),
            (Kind::Hash, r"\b[0-9a-f]{7,64}\b"),
            (Kind::Number, r"\b\d{4,}\b"),
        ]
        .into_iter()
        .filter_map(|(k, p)| Some((k, Regex::new(p).ok()?)))
        .collect()
    })
}

/// Labels for `n` hints: single letters while they last, else two letters each
/// (so no label is a prefix of another).
pub fn labels(n: usize) -> Vec<String> {
    let letters: Vec<char> = ALPHABET.chars().collect();
    if n <= letters.len() {
        return letters[..n].iter().map(|c| c.to_string()).collect();
    }
    letters.iter().flat_map(|&a| letters.iter().map(move |&b| format!("{a}{b}"))).take(n).collect()
}

/// Everything worth picking on the screen of `term` (`lines` rows tall) that `keep`
/// accepts, labeled, with the nearest to the bottom getting the shortest labels.
pub fn find<T: EventListener>(term: &Term<T>, lines: usize, keep: impl Fn(Kind, &str) -> bool) -> Vec<Hint> {
    let grid = term.grid();
    let cols = grid.columns();
    let offset = grid.display_offset() as i32;
    let rows = lines.min(grid.screen_lines());
    let mut found: Vec<(Point, Point, String, Kind)> = Vec::new();

    // OSC 8 hyperlinks: one hint per run of cells with the same link.
    for row in 0..rows {
        let line = Line(row as i32 - offset);
        let mut c = 0;
        while c < cols {
            let uri = grid[Point::new(line, Column(c))].hyperlink().map(|h| h.uri().to_string()).filter(|u| !u.starts_with("nterm:"));
            let Some(uri) = uri else {
                c += 1;
                continue;
            };
            let start = c;
            while c + 1 < cols && grid[Point::new(line, Column(c + 1))].hyperlink().is_some_and(|h| h.uri() == uri) {
                c += 1;
            }
            found.push((Point::new(line, Column(start)), Point::new(line, Column(c)), uri, Kind::Url));
            c += 1;
        }
    }

    // Text, a logical (wrapped) line at a time.
    let mut row = 0;
    while row < rows {
        let mut cells: Vec<(Point, char)> = Vec::new();
        loop {
            let line = Line(row as i32 - offset);
            for c in 0..cols {
                let p = Point::new(line, Column(c));
                let cell = &grid[p];
                if !cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    cells.push((p, cell.c));
                }
            }
            let wraps = grid[Point::new(line, Column(cols - 1))].flags.contains(Flags::WRAPLINE);
            row += 1;
            if !wraps || row >= rows {
                break;
            }
        }
        let chars: Vec<char> = cells.iter().map(|&(_, c)| c).collect();
        let mut spans: Vec<(usize, usize, Kind)> = Vec::new();
        for (s, e) in crate::links::find_urls(&chars) {
            spans.push((s, e, Kind::Url));
        }
        for (s, e, file) in crate::links::find_paths(&chars) {
            // "41.87s" and "1.2.3" aren't file names.
            let bare = !file.path.contains(['/', '\\']);
            let stem = file.path.rsplit_once('.').map_or(file.path.as_str(), |(n, _)| n);
            if bare && !stem.chars().any(char::is_alphabetic) {
                continue;
            }
            spans.push((s, e, Kind::Path));
        }
        // Regexes run on the string; map byte offsets back to chars.
        let text: String = chars.iter().collect();
        let char_at: Vec<usize> = {
            let mut v = vec![0; text.len() + 1];
            for (ci, (bi, ch)) in text.char_indices().enumerate() {
                v[bi..bi + ch.len_utf8()].fill(ci);
            }
            v[text.len()] = chars.len();
            v
        };
        for (kind, re) in patterns() {
            for m in re.find_iter(&text) {
                let s = m.as_str();
                // A hash has letters and digits; all-digit runs are numbers.
                if *kind == Kind::Hash && (!s.bytes().any(|b| b.is_ascii_digit()) || !s.bytes().any(|b| b.is_ascii_alphabetic())) {
                    continue;
                }
                spans.push((char_at[m.start()], char_at[m.end()] - 1, *kind));
            }
        }
        // Earlier kinds win overlaps (a URL over the hash inside it).
        let mut taken: Vec<(usize, usize)> = Vec::new();
        for (s, e, kind) in spans {
            if taken.iter().any(|&(ts, te)| s <= te && ts <= e) {
                continue;
            }
            if found.iter().any(|(fs, fe, ..)| cells[s].0 <= *fe && *fs <= cells[e].0) {
                continue;
            }
            taken.push((s, e));
            found.push((cells[s].0, cells[e].0, chars[s..=e].iter().collect(), kind));
        }
    }

    found.retain(|(_, _, text, kind)| keep(*kind, text));
    // The same text twice gets the same label.
    found.sort_by_key(|f| std::cmp::Reverse(f.0));
    let mut unique: Vec<String> = Vec::new();
    for (_, _, text, _) in &found {
        if !unique.contains(text) {
            unique.push(text.clone());
        }
    }
    let names = labels(unique.len());
    let mut hints: Vec<Hint> = found
        .into_iter()
        .map(|(start, end, text, kind)| {
            let label = names[unique.iter().position(|t| *t == text).unwrap_or(0)].clone();
            Hint { start, end, text, kind, label }
        })
        .collect();
    hints.sort_by_key(|h| h.start);
    hints
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::term::test::TermSize;
    use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};

    fn term(text: &str, cols: usize, lines: usize) -> Term<VoidListener> {
        let mut term = Term::new(Config::default(), &TermSize::new(cols, lines), VoidListener);
        Processor::<StdSyncHandler>::new().advance(&mut term, text.replace('\n', "\r\n").as_bytes());
        term
    }

    #[test]
    fn finds_things_worth_copying() {
        let t = term(
            "commit 3f2a9c1e Merge https://github.com/vele/nterm/pull/12\nsrc/app.rs:120:5 at 192.168.1.20:8080 pid 48213 v1.2 in 41.87s\nid 123e4567-e89b-12d3-a456-426614174000 and deadbeef, 42\n",
            80,
            6,
        );
        let hints = find(&t, 6, |_, _| true);
        let got: Vec<(&str, Kind)> = hints.iter().map(|h| (h.text.as_str(), h.kind)).collect();
        assert_eq!(
            got,
            [
                ("3f2a9c1e", Kind::Hash),
                ("https://github.com/vele/nterm/pull/12", Kind::Url),
                ("src/app.rs:120:5", Kind::Path),
                ("192.168.1.20:8080", Kind::Ip),
                ("48213", Kind::Number),
                ("123e4567-e89b-12d3-a456-426614174000", Kind::Uuid),
            ]
        );
        // The bottom-most hint gets the first label.
        assert_eq!(hints.last().unwrap().label, "a");
    }

    #[test]
    fn urls_that_wrap_are_one_hint() {
        let t = term("see https://example.com/a/very/long/path/that/wraps ok\n", 20, 5);
        let hints = find(&t, 5, |_, _| true);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].text, "https://example.com/a/very/long/path/that/wraps");
        assert_eq!(hints[0].start.line, Line(0));
        assert!(hints[0].end.line > Line(0));
    }

    #[test]
    fn labels_are_prefix_free() {
        assert_eq!(labels(3), ["a", "s", "d"]);
        let many = labels(30);
        assert_eq!(many.len(), 30);
        assert!(many.iter().all(|l| l.len() == 2));
        let mut qs = QuickSelect { mode: Mode::Copy, hints: Vec::new(), typed: String::new() };
        qs.hints = many.iter().map(|l| Hint { start: Point::new(Line(0), Column(0)), end: Point::new(Line(0), Column(0)), text: l.clone(), kind: Kind::Number, label: l.clone() }).collect();
        assert_eq!(qs.type_char('a'), Pick::More);
        assert_eq!(qs.type_char('S'), Pick::Chosen(1));
        let mut qs = QuickSelect { typed: String::new(), ..qs };
        assert_eq!(qs.type_char('9'), Pick::Miss);
        assert_eq!(qs.typed, "");
    }
}
