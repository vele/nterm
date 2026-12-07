//! Finding the hyperlink under the mouse: OSC 8 links first, then URLs in the text,
//! following lines that wrap, then things that look like file paths
//! (`src/app.rs:120:5`), which the app checks exist before treating them as links.

use std::path::{Path, PathBuf};

use alacritty_terminal::Term;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub start: Point,
    pub end: Point,
    /// The URL, or for a file the path as the shell spells it.
    pub url: String,
    /// Set when the link is a file path that exists.
    pub file: Option<FileTarget>,
}

/// A file path from the output, found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTarget {
    /// Where this process can open it (`\\wsl.localhost\...` for WSL files).
    pub host: PathBuf,
    /// The absolute path as the pane's shell sees it.
    pub shell_path: String,
    pub line: Option<u32>,
    pub col: Option<u32>,
    pub dir: bool,
    /// The WSL distro the file lives in, for VS Code's remote mode.
    pub distro: Option<String>,
}

impl FileTarget {
    /// `path:line:col`, as shown and as editors take it.
    pub fn with_position(&self, path: &str) -> String {
        match (self.line, self.col) {
            (Some(l), Some(c)) => format!("{path}:{l}:{c}"),
            (Some(l), None) => format!("{path}:{l}"),
            _ => path.to_string(),
        }
    }
}

/// The path in a `file://host/path` URI (percent-decoded; `/C:/x` becomes `C:/x`).
pub fn file_uri_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let path = &rest[rest.find('/')?..];
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%' && i + 2 < bytes.len()).then(|| std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())).flatten();
        match hex {
            Some(v) => {
                out.push(v);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    let path = String::from_utf8(out).ok()?;
    let b = path.as_bytes();
    Some(if b.len() > 2 && b[2] == b':' && b[1].is_ascii_alphabetic() { path[1..].to_string() } else { path })
}

/// Find `file` on disk, relative to the pane's directory. `posix` is true for shells
/// that use / paths (WSL, Git Bash, Unix); `distro` maps WSL paths to the host.
pub fn resolve_file(file: &FileRef, cwd: Option<&str>, posix: bool, distro: Option<&str>) -> Option<FileTarget> {
    // `git diff` prints a/ and b/ in front of paths.
    let mut candidates = vec![file.path.clone()];
    for prefix in ["a/", "b/"] {
        if let Some(rest) = file.path.strip_prefix(prefix) {
            candidates.push(rest.to_string());
        }
    }
    for path in candidates {
        let absolute = path.starts_with('/')
            || path.starts_with('\\')
            || (path.len() > 2 && path.as_bytes()[1] == b':' && matches!(path.as_bytes()[2], b'\\' | b'/'));
        let shell_path = if absolute {
            path.clone()
        } else if path.starts_with('~') {
            continue;
        } else {
            let cwd = cwd?;
            let rel = path.trim_start_matches("./");
            if posix {
                format!("{}/{rel}", cwd.trim_end_matches('/'))
            } else {
                Path::new(cwd).join(rel).to_string_lossy().into_owned()
            }
        };
        let host = nterm_git::host_path(&shell_path, distro);
        if let Ok(meta) = std::fs::metadata(&host) {
            return Some(FileTarget { host, shell_path, line: file.line, col: file.col, dir: meta.is_dir(), distro: distro.map(String::from) });
        }
    }
    None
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
        return Some(Link { start, end, url: link.uri().to_string(), file: None });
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
    Some(Link { start: cells[s].0, end: cells[e].0, url: text[s..=e].iter().collect(), file: None })
}

/// A file path as printed, with the line and column after it, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRef {
    pub path: String,
    pub line: Option<u32>,
    pub col: Option<u32>,
}

/// Something under `point` that looks like a file path (not checked against the disk).
pub fn path_at<T: EventListener>(term: &Term<T>, point: Point) -> Option<(Point, Point, FileRef)> {
    let grid = term.grid();
    let cols = grid.columns();
    if point.line < grid.topmost_line() || point.line > grid.bottommost_line() || point.column.0 >= cols {
        return None;
    }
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
    for line in (first.0..=last.0).map(Line) {
        for c in 0..cols {
            let p = Point::new(line, Column(c));
            let cell = &grid[p];
            if !cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                cells.push((p, cell.c));
            }
        }
    }
    let text: Vec<char> = cells.iter().map(|&(_, c)| c).collect();
    let (s, e, file) = find_paths(&text).into_iter().find(|&(s, e, _)| cells[s].0 <= point && point <= cells[e].0)?;
    Some((cells[s].0, cells[e].0, file))
}

/// Path-like spans in `text` (inclusive char ranges): `src/app.rs:12:5`, `./run.sh`,
/// `/home/me/x.txt`, `C:\src\a.cs(12,5)`, `README.md`.
pub fn find_paths(text: &[char]) -> Vec<(usize, usize, FileRef)> {
    let is_sep = |c: char| c.is_whitespace() || "\"'`<>|[]{}".contains(c) || c == '\0';
    let mut out = Vec::new();
    let mut i = 0;
    while i < text.len() {
        if is_sep(text[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < text.len() && !is_sep(text[i]) {
            i += 1;
        }
        if let Some((s, e, file)) = parse_path_token(&text[start..i]) {
            out.push((start + s, start + e, file));
        }
    }
    out
}

/// One whitespace-separated token: trim the punctuation around it, split off a
/// `:line:col` or `(line,col)` suffix, and keep it if it looks like a path.
fn parse_path_token(tok: &[char]) -> Option<(usize, usize, FileRef)> {
    let mut s = 0;
    let mut e = tok.len();
    while s < e && "([{'\"".contains(tok[s]) {
        s += 1;
    }
    // Trailing prose punctuation, and a ')' that closes something before the token.
    while e > s && ".,;:!?'\"".contains(tok[e - 1]) {
        e -= 1;
    }
    let body: String = tok[s..e].iter().collect();
    if body.contains("://") || body.len() < 3 {
        return None;
    }
    // (line,col) / (line) suffix, as compilers on Windows print.
    let (mut path, mut line, mut col) = (body.clone(), None, None);
    if let Some(open) = body.rfind('(').filter(|_| body.ends_with(')')) {
        let inner = &body[open + 1..body.len() - 1];
        let mut nums = inner.split(',').map(|n| n.trim().parse::<u32>().ok());
        if let Some(Some(l)) = nums.next() {
            line = Some(l);
            col = nums.next().flatten();
            path = body[..open].to_string();
        }
    } else if body.ends_with(')') && !body.contains('(') {
        path.pop();
        e -= 1;
    }
    if line.is_none() {
        // :line[:col][:] — but not the colon of a drive letter.
        let drive = path.len() >= 2 && path.as_bytes()[1] == b':' && path.as_bytes()[0].is_ascii_alphabetic();
        let mut parts: Vec<&str> = path.split(':').collect();
        let min_parts = if drive { 2 } else { 1 };
        let mut nums = Vec::new();
        while parts.len() > min_parts && parts.last().is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) {
            nums.insert(0, parts.pop().unwrap_or_default().parse::<u32>().ok());
        }
        if !nums.is_empty() {
            line = nums.first().copied().flatten();
            col = nums.get(1).copied().flatten();
            path = parts.join(":");
        }
    }
    if !looks_like_path(&path) {
        return None;
    }
    Some((s, e - 1, FileRef { path, line, col }))
}

fn looks_like_path(p: &str) -> bool {
    if p.is_empty() || p.chars().any(|c| c.is_control()) {
        return false;
    }
    if p.contains('/') || p.contains('\\') {
        // Something on each side of a separator, or an absolute / ./ / ~/ start.
        return p.chars().any(|c| c.is_alphanumeric()) && !p.chars().all(|c| c == '/' || c == '.');
    }
    // A bare file name needs an extension with a letter in it (not "1.2" or "v0.3").
    match p.rsplit_once('.') {
        Some((name, ext)) => {
            !name.is_empty() && !ext.is_empty() && ext.len() <= 10 && ext.chars().all(|c| c.is_ascii_alphanumeric()) && ext.chars().any(|c| c.is_ascii_alphabetic())
        }
        None => false,
    }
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

    fn paths(s: &str) -> Vec<(String, Option<u32>, Option<u32>)> {
        let chars: Vec<char> = s.chars().collect();
        find_paths(&chars).into_iter().map(|(_, _, f)| (f.path, f.line, f.col)).collect()
    }

    #[test]
    fn finds_paths() {
        let p = |s: &str, l: Option<u32>, c: Option<u32>| (s.to_string(), l, c);
        assert_eq!(paths("--> crates/nterm/src/app.rs:1290:31"), vec![p("crates/nterm/src/app.rs", Some(1290), Some(31))]);
        assert_eq!(paths("Updated (src/links.rs) and README.md."), vec![p("src/links.rs", None, None), p("README.md", None, None)]);
        assert_eq!(paths(r"C:\src\App.cs(12,5): error"), vec![p(r"C:\src\App.cs", Some(12), Some(5))]);
        assert_eq!(paths(r"at C:\src\a.rs:7"), vec![p(r"C:\src\a.rs", Some(7), None)]);
        assert_eq!(paths("see ./run.sh and ~/notes.txt:3:"), vec![p("./run.sh", None, None), p("~/notes.txt", Some(3), None)]);
        // Candidates only: the app keeps the ones that exist.
        assert_eq!(paths("v0.3.0 is 1.5 times faster"), vec![]);
        assert!(paths("https://github.com/vele/nterm and / and ..").is_empty());
    }

    #[test]
    fn file_uris() {
        assert_eq!(file_uri_path("file://box/home/me/my%20app/x.rs").as_deref(), Some("/home/me/my app/x.rs"));
        assert_eq!(file_uri_path("file:///C:/src/a.rs").as_deref(), Some("C:/src/a.rs"));
        assert_eq!(file_uri_path("https://x"), None);
    }

    #[test]
    fn resolves_relative_paths() {
        let dir = std::env::temp_dir().join(format!("nterm-links-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/app.rs"), "").unwrap();
        let cwd = dir.to_string_lossy().into_owned();
        let posix = !cfg!(windows);
        let f = FileRef { path: "b/src/app.rs".into(), line: Some(3), col: None };
        let t = resolve_file(&f, Some(&cwd), posix, None).unwrap();
        assert!(t.host.ends_with("app.rs") && !t.dir && t.line == Some(3));
        assert_eq!(t.with_position("x"), "x:3");
        assert!(resolve_file(&FileRef { path: "src".into(), line: None, col: None }, Some(&cwd), posix, None).unwrap().dir);
        assert!(resolve_file(&FileRef { path: "nope.rs".into(), line: None, col: None }, Some(&cwd), posix, None).is_none());
        std::fs::remove_dir_all(&dir).ok();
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
