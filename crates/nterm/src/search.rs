//! Find in the scrollback (live, highlighted) and in the on-disk history of all panes.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Direction, Point, Side};
use alacritty_terminal::term::Term;
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};
use chrono::{Local, TimeZone};
use nterm_render::{HistoryRow, SearchView};
use nterm_term::history::{self, HistoryHit};
use winit::event_loop::EventLoopProxy;

use crate::app::UserEvent;

/// Counting stops here so huge scrollbacks stay responsive.
const MAX_COUNT: usize = 9_999;
const HISTORY_LIMIT: usize = 500;

pub struct SearchState {
    pub query: String,
    pub history_mode: bool,
    regex: Option<RegexSearch>,
    pub current: Option<Match>,
    /// Matches in the whole scrollback when the query last changed, oldest first.
    total: usize,
    index: Option<usize>,
    pub hits: Vec<HistoryHit>,
    pub selected: usize,
    context: Vec<(u64, String, bool)>,
    pending: bool,
    generation: Arc<AtomicU64>,
    pub flash: Option<&'static str>,
    /// The query is a regular expression (Alt+R).
    pub regex_mode: bool,
    /// Match whole words only (Alt+W).
    pub whole_word: bool,
    invalid: bool,
}

impl SearchState {
    pub fn new() -> Self {
        Self {
            query: String::new(),
            history_mode: false,
            regex: None,
            current: None,
            total: 0,
            index: None,
            hits: Vec::new(),
            selected: 0,
            context: Vec::new(),
            pending: false,
            generation: Arc::new(AtomicU64::new(0)),
            flash: None,
            regex_mode: false,
            whole_word: false,
            invalid: false,
        }
    }

    /// Re-run the search after the query or mode changed.
    pub fn update<T: EventListener>(&mut self, term: &mut Term<T>, proxy: &EventLoopProxy<UserEvent>) {
        self.flash = None;
        if self.history_mode {
            self.search_history(proxy);
        } else {
            self.search_buffer(term);
        }
    }

    fn search_buffer<T: EventListener>(&mut self, term: &mut Term<T>) {
        self.current = None;
        self.total = 0;
        self.index = None;
        self.regex = None;
        self.invalid = false;
        if !self.query.is_empty() {
            let pattern = pattern(&self.query, self.regex_mode, self.whole_word);
            self.regex = RegexSearch::new(&pattern).ok();
            self.invalid = self.regex.is_none();
        }
        let Some(regex) = self.regex.as_mut() else { return };

        let start = Point::new(term.topmost_line(), Column(0));
        let end = Point::new(term.bottommost_line(), term.last_column());
        let all: Vec<Match> = RegexIter::new(start, end, Direction::Right, term, regex).take(MAX_COUNT).collect();
        self.total = all.len();
        // Start from the most recent match, like scrolling up from the prompt.
        if let Some(last) = all.last() {
            self.index = Some(all.len() - 1);
            self.current = Some(last.clone());
            term.scroll_to_point(*last.start());
        }
    }

    /// Jump to the next older (`older = true`) or newer match.
    pub fn step<T: EventListener>(&mut self, term: &mut Term<T>, older: bool) {
        let Some(regex) = self.regex.as_mut() else { return };
        let (origin, direction, side) = match (&self.current, older) {
            (Some(m), true) => (*m.start(), Direction::Left, Side::Left),
            (Some(m), false) => (*m.end(), Direction::Right, Side::Right),
            (None, _) => (Point::new(term.bottommost_line(), term.last_column()), Direction::Left, Side::Right),
        };
        // Step one cell past the current match so it isn't found again.
        let origin = match direction {
            Direction::Left => origin.sub(term, alacritty_terminal::index::Boundary::None, 1),
            Direction::Right => origin.add(term, alacritty_terminal::index::Boundary::None, 1),
        };
        if let Some(m) = term.search_next(regex, origin, direction, side, None) {
            term.scroll_to_point(*m.start());
            // Position = matches from the top up to this one (cheap next to a full redraw).
            let top = Point::new(term.topmost_line(), Column(0));
            let before = RegexIter::new(top, *m.end(), Direction::Right, term, regex).take(MAX_COUNT).count();
            self.index = Some(before.saturating_sub(1));
            self.current = Some(m);
        }
    }

    fn search_history(&mut self, proxy: &EventLoopProxy<UserEvent>) {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        if self.query.is_empty() {
            self.hits.clear();
            self.context.clear();
            self.pending = false;
            return;
        }
        self.pending = true;
        let query = self.query.clone();
        let current = self.generation.clone();
        let proxy = proxy.clone();
        std::thread::spawn(move || {
            // Debounce typing: only the latest query runs.
            std::thread::sleep(Duration::from_millis(150));
            if current.load(Ordering::SeqCst) != generation {
                return;
            }
            let hits = history::search(&query, HISTORY_LIMIT);
            let _ = proxy.send_event(UserEvent::HistoryResults(generation, hits));
        });
    }

    pub fn history_results(&mut self, generation: u64, hits: Vec<HistoryHit>) {
        if generation != self.generation.load(Ordering::SeqCst) {
            return;
        }
        self.pending = false;
        self.hits = hits;
        self.selected = 0;
        self.load_context();
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.hits.is_empty() {
            return;
        }
        let n = self.hits.len() as isize;
        self.selected = (self.selected as isize + delta).clamp(0, n - 1) as usize;
        self.load_context();
    }

    fn load_context(&mut self) {
        self.context = self.hits.get(self.selected).map(|h| history::context(h, 4)).unwrap_or_default();
    }

    pub fn selected_text(&self) -> Option<&str> {
        self.hits.get(self.selected).map(|h| h.text.as_str())
    }

    /// Build what the renderer draws; `term` gives the visible range for highlights.
    pub fn view<T: EventListener>(&mut self, term: Option<&Term<T>>) -> SearchView<'_> {
        let mut matches = Vec::new();
        if let (Some(term), Some(regex), false) = (term, self.regex.as_mut(), self.history_mode) {
            let offset = term.grid().display_offset() as i32;
            let top = Point::new(alacritty_terminal::index::Line(-offset), Column(0));
            let bottom = Point::new(
                alacritty_terminal::index::Line(term.screen_lines() as i32 - 1 - offset),
                term.last_column(),
            );
            matches = RegexIter::new(top, bottom, Direction::Right, term, regex)
                .take(2000)
                .map(|m| (*m.start(), *m.end()))
                .collect();
        }

        let status = if let Some(flash) = self.flash {
            flash.to_string()
        } else if self.history_mode {
            match (self.pending, self.hits.len()) {
                (true, _) => "searching…".into(),
                (false, 0) if !self.query.is_empty() => "no matches".into(),
                (false, 0) => String::new(),
                (false, n) if n >= HISTORY_LIMIT => format!("{n}+ lines"),
                (false, n) => format!("{n} lines"),
            }
        } else if self.invalid {
            "invalid regex".into()
        } else {
            match (self.total, self.index) {
                (0, _) if !self.query.is_empty() => "no matches".into(),
                (0, _) => String::new(),
                (t, Some(i)) => format!("{} of {}{}", t - i, t, if t >= MAX_COUNT { "+" } else { "" }),
                (t, None) => format!("{t}"),
            }
        };

        // Which options are on, in front of the count.
        let options: Vec<&str> = [(self.regex_mode, ".* regex"), (self.whole_word, "\\b word")].iter().filter(|(on, _)| *on && !self.history_mode).map(|(_, l)| *l).collect();
        let status = if options.is_empty() { status } else { format!("{}  {status}", options.join(" · ")) };
        let now = chrono::Utc::now().timestamp_millis() as u64;
        let results = self
            .hits
            .iter()
            .map(|h| HistoryRow { when: format_when(h.ts, now), profile: h.profile.clone(), text: h.text.clone() })
            .collect();
        let context = self.context.iter().map(|(ts, t, hit)| (clock(*ts), t.clone(), *hit)).collect();

        SearchView {
            query: &self.query,
            history_mode: self.history_mode,
            status,
            matches,
            current: self.current.as_ref().map(|m| (*m.start(), *m.end())),
            results,
            selected: self.selected,
            context,
        }
    }
}

/// The regex for a query: literal unless `regex`, wrapped in word boundaries for `word`.
fn pattern(query: &str, regex: bool, word: bool) -> String {
    let body = if regex { query.to_string() } else { escape(query) };
    if word { format!("\\b(?:{body})\\b") } else { body }
}

/// Treat the query as literal text.
fn escape(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    for c in query.chars() {
        if "\\.+*?()|[]{}^$".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn clock(ts: u64) -> String {
    Local.timestamp_millis_opt(ts as i64).single().map(|t| t.format("%H:%M:%S").to_string()).unwrap_or_default()
}

/// `14:03:22  2h ago`, or `Dec 04 14:03  2d ago` for older lines.
fn format_when(ts: u64, now: u64) -> String {
    let Some(t) = Local.timestamp_millis_opt(ts as i64).single() else { return String::new() };
    let age = now.saturating_sub(ts) / 1000;
    let rel = match age {
        0..60 => "now".to_string(),
        60..3600 => format!("{}m ago", age / 60),
        3600..86_400 => format!("{}h{:02}m ago", age / 3600, age % 3600 / 60),
        _ => format!("{}d ago", age / 86_400),
    };
    let abs = if age < 86_400 { t.format("%H:%M:%S").to_string() } else { t.format("%b %d %H:%M").to_string() };
    format!("{abs}  {rel}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        assert_eq!(pattern("a.b", false, false), "a\\.b");
        assert_eq!(pattern("a.b", true, false), "a.b");
        assert_eq!(pattern("err", false, true), "\\b(?:err)\\b");
    }

    fn term_with(text: &str) -> Term<alacritty_terminal::event::VoidListener> {
        use alacritty_terminal::vte::ansi::Processor;
        let size = nterm_term::GridSize { cols: 40, lines: 5, cell_width: 8, cell_height: 16 };
        let mut term = Term::new(Default::default(), &size, alacritty_terminal::event::VoidListener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, text.replace('\n', "\r\n").as_bytes());
        term
    }

    fn status(s: &mut SearchState, term: &Term<alacritty_terminal::event::VoidListener>) -> String {
        s.view(Some(term)).status
    }

    #[test]
    fn finds_and_steps_through_scrollback() {
        let mut term = term_with("error one\nok\nError two\nok\nok\nok\nok\nok\nerror three\n");
        let mut s = SearchState::new();
        s.query = "error".into();
        s.search_buffer(&mut term);
        assert_eq!(status(&mut s, &term), "1 of 3");
        s.step(&mut term, true);
        assert_eq!(status(&mut s, &term), "2 of 3");
        s.step(&mut term, true);
        assert_eq!(status(&mut s, &term), "3 of 3");
        // The oldest match is in scrollback: the view scrolled up to it.
        assert!(term.grid().display_offset() > 0);
        s.step(&mut term, false);
        assert_eq!(status(&mut s, &term), "2 of 3");
    }

    #[test]
    fn smart_case_and_no_match() {
        let mut term = term_with("error one\nError two\n");
        let mut s = SearchState::new();
        s.query = "Error".into();
        s.search_buffer(&mut term);
        assert_eq!(status(&mut s, &term), "1 of 1");
        s.query = "nothing".into();
        s.search_buffer(&mut term);
        assert_eq!(status(&mut s, &term), "no matches");
    }

    #[test]
    fn escapes_regex() {
        assert_eq!(escape("a.b(c)*"), r"a\.b\(c\)\*");
    }

    #[test]
    fn relative_times() {
        let now = 10_000_000_000u64;
        assert!(format_when(now - 30_000, now).ends_with("now"));
        assert!(format_when(now - 2 * 3_600_000 - 13 * 60_000, now).ends_with("2h13m ago"));
        assert!(format_when(now - 3 * 86_400_000, now).ends_with("3d ago"));
    }
}

