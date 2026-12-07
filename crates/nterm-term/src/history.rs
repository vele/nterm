//! Persistent, timestamped text history of everything a pane printed.
//!
//! Scrollback in memory is bounded; this log isn't, so "what did that build print three
//! hours ago" stays answerable. Output is reduced to plain text lines with a tiny VT
//! interpreter. Programs that redraw (progress bars, Claude Code's UI) move the cursor up
//! and rewrite lines, so finished lines stay *pending* while they can still be redrawn
//! and are only committed once they've scrolled out of reach. That keeps redraw frames
//! out of the log.
//!
//! File format, one file per pane under `<local data>/nterm/history/`:
//! a header line `#nterm\t<profile>\t<start unix ms>`, then `<unix ms>\t<text>` per line.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use alacritty_terminal::vte::{Params, Parser, Perform};

/// Lines a program can still reach with cursor-up before they're committed.
const PENDING_LINES: usize = 256;
/// Pending lines older than this are committed even if still reachable: redraws only
/// touch the last few screens' worth of recent output.
const COMMIT_AFTER_MS: u64 = 60_000;
/// Longest line kept; longer lines are cut (minified JSON, base64 blobs...).
const MAX_LINE: usize = 4096;
/// Stop writing a pane's log beyond this size.
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;

pub fn history_dir() -> PathBuf {
    dirs::data_local_dir().unwrap_or_else(std::env::temp_dir).join("nterm").join("history")
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Delete history files older than `days`.
pub fn prune(days: u64) {
    let Ok(entries) = fs::read_dir(history_dir()) else { return };
    let cutoff = SystemTime::now() - Duration::from_secs(days * 86_400);
    for e in entries.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < cutoff);
        if old {
            let _ = fs::remove_file(e.path());
        }
    }
}

struct Pending {
    ts: u64,
    text: String,
}

/// Turns PTY output into committed text lines.
struct LineBuilder {
    line: Vec<char>,
    col: usize,
    line_started: Option<u64>,
    pending: VecDeque<Pending>,
    alt_screen: bool,
    committed: Vec<(u64, String)>,
}

impl LineBuilder {
    fn new() -> Self {
        Self {
            line: Vec::new(),
            col: 0,
            line_started: None,
            pending: VecDeque::new(),
            alt_screen: false,
            committed: Vec::new(),
        }
    }

    fn finish_line(&mut self) {
        let text: String = self.line.iter().collect::<String>().trim_end().to_string();
        let ts = self.line_started.take().unwrap_or_else(now_ms);
        self.line.clear();
        self.col = 0;
        self.pending.push_back(Pending { ts, text });
        while self.pending.len() > PENDING_LINES {
            self.commit_oldest();
        }
    }

    fn commit_oldest(&mut self) {
        if let Some(p) = self.pending.pop_front()
            && !p.text.is_empty() {
                self.committed.push((p.ts, p.text));
            }
    }

    fn commit_all(&mut self) {
        if !self.line.is_empty() {
            self.finish_line();
        }
        while !self.pending.is_empty() {
            self.commit_oldest();
        }
    }

    /// Cursor moved up `n` lines: those pending lines are about to be redrawn.
    fn cursor_up(&mut self, n: usize) {
        self.line.clear();
        self.col = 0;
        for _ in 0..n {
            if self.pending.pop_back().is_none() {
                break;
            }
        }
    }
}

fn param(params: &Params, index: usize, default: usize) -> usize {
    params
        .iter()
        .nth(index)
        .and_then(|p| p.first().copied())
        .map(|v| if v == 0 { default } else { v as usize })
        .unwrap_or(default)
}

impl Perform for LineBuilder {
    fn print(&mut self, c: char) {
        if self.alt_screen {
            return;
        }
        self.line_started.get_or_insert_with(now_ms);
        if self.col >= MAX_LINE {
            return;
        }
        if self.col < self.line.len() {
            self.line[self.col] = c;
        } else {
            self.line.resize(self.col, ' ');
            self.line.push(c);
        }
        self.col += 1;
    }

    fn execute(&mut self, byte: u8) {
        if self.alt_screen {
            return;
        }
        match byte {
            b'\n' => self.finish_line(),
            b'\r' => self.col = 0,
            0x08 => self.col = self.col.saturating_sub(1),
            b'\t' => self.col = (self.col / 8 + 1) * 8,
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        if intermediates == *b"?" && matches!(action, 'h' | 'l') {
            let alt = params.iter().any(|p| matches!(p.first(), Some(1049 | 1047 | 47)));
            if alt {
                self.alt_screen = action == 'h';
                self.line.clear();
                self.col = 0;
            }
            return;
        }
        if self.alt_screen || !intermediates.is_empty() {
            return;
        }
        match action {
            'K' => match param(params, 0, 0) {
                0 => self.line.truncate(self.col),
                1 => self.line.iter_mut().take(self.col + 1).for_each(|c| *c = ' '),
                _ => self.line.clear(),
            },
            'G' | '`' => self.col = param(params, 0, 1) - 1,
            'C' => self.col += param(params, 0, 1),
            'D' => self.col = self.col.saturating_sub(param(params, 0, 1)),
            'A' | 'F' => self.cursor_up(param(params, 0, 1)),
            // Clear screen: the program is starting over; what's pending was the old screen.
            'J' if param(params, 0, 0) >= 2 => {
                self.line.clear();
                self.col = 0;
            }
            _ => {}
        }
    }
}

/// Secrets nterm handed out (from the vault panel): never written to a log.
static SECRETS: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

/// Keep `secret` out of every history file from now on (lines still pending are covered too).
pub fn redact(secret: &str) {
    if secret.chars().count() < 4 {
        return;
    }
    if let Ok(mut s) = SECRETS.write()
        && !s.iter().any(|x| x == secret)
    {
        s.push(secret.to_string());
        // Longest first, so a secret containing another is replaced whole.
        s.sort_by_key(|x| std::cmp::Reverse(x.len()));
    }
}

fn redacted(text: &str) -> std::borrow::Cow<'_, str> {
    let Ok(secrets) = SECRETS.read() else { return text.into() };
    let mut out = std::borrow::Cow::Borrowed(text);
    for s in secrets.iter().filter(|s| text.contains(s.as_str())) {
        out = out.replace(s.as_str(), "••••••").into();
    }
    out
}

/// Records one pane's output to its history file.
pub struct HistoryWriter {
    parser: Parser,
    builder: LineBuilder,
    out: Option<BufWriter<File>>,
    written: u64,
}

impl HistoryWriter {
    pub fn create(pane_id: u64, profile: &str) -> Self {
        let dir = history_dir();
        let out = fs::create_dir_all(&dir).ok().and_then(|_| {
            let start = now_ms();
            let slug: String =
                profile.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
            let path = dir.join(format!("{start}-{}-{pane_id}-{slug}.log", std::process::id()));
            let mut file = BufWriter::new(File::create(&path).ok()?);
            writeln!(file, "#nterm\t{profile}\t{start}").ok()?;
            Some(file)
        });
        Self { parser: Parser::new(), builder: LineBuilder::new(), out, written: 0 }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        if self.out.is_none() {
            return;
        }
        self.parser.advance(&mut self.builder, bytes);
        let cutoff = now_ms().saturating_sub(COMMIT_AFTER_MS);
        while self.builder.pending.front().is_some_and(|p| p.ts < cutoff) {
            self.builder.commit_oldest();
        }
        self.write_committed();
    }

    fn write_committed(&mut self) {
        let Some(out) = self.out.as_mut() else { return };
        for (ts, text) in self.builder.committed.drain(..) {
            let text = redacted(&text);
            self.written += text.len() as u64 + 16;
            if self.written > MAX_FILE_BYTES || writeln!(out, "{ts}\t{text}").is_err() {
                self.out = None;
                return;
            }
        }
        let _ = out.flush();
    }
}

impl Drop for HistoryWriter {
    fn drop(&mut self) {
        self.builder.commit_all();
        self.write_committed();
    }
}

/// A history line that matched a search.
#[derive(Debug, Clone)]
pub struct HistoryHit {
    pub ts: u64,
    pub profile: String,
    pub text: String,
    pub file: PathBuf,
    /// Line number in the file, for fetching context.
    pub line_no: usize,
}

/// Case-insensitive (unless the query has capitals) search over all history files,
/// newest first, stopping after `limit` hits.
pub fn search(query: &str, limit: usize) -> Vec<HistoryHit> {
    search_in(&history_dir(), query, limit)
}

pub fn search_in(dir: &Path, query: &str, limit: usize) -> Vec<HistoryHit> {
    if query.is_empty() {
        return Vec::new();
    }
    let smart_case = query.chars().any(char::is_uppercase);
    let needle = if smart_case { query.to_string() } else { query.to_lowercase() };

    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .map(|it| it.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "log")).collect())
        .unwrap_or_default();
    // Names start with the start time; newest first.
    files.sort();
    files.reverse();

    let mut hits = Vec::new();
    for file in files {
        let Ok(f) = File::open(&file) else { continue };
        let mut profile = String::new();
        let mut file_hits = Vec::new();
        for (line_no, line) in BufReader::new(f).lines().map_while(Result::ok).enumerate() {
            if line_no == 0 {
                profile = line.split('\t').nth(1).unwrap_or_default().to_string();
                continue;
            }
            let Some((ts, text)) = line.split_once('\t') else { continue };
            let found = if smart_case { text.contains(&needle) } else { text.to_lowercase().contains(&needle) };
            if found {
                file_hits.push(HistoryHit {
                    ts: ts.parse().unwrap_or(0),
                    profile: profile.clone(),
                    text: text.to_string(),
                    file: file.clone(),
                    line_no,
                });
            }
        }
        // Newest lines first within a file too.
        file_hits.reverse();
        hits.extend(file_hits);
        if hits.len() >= limit {
            break;
        }
    }
    hits.sort_by_key(|h| std::cmp::Reverse(h.ts));
    hits.truncate(limit);
    hits
}

/// Lines around a hit, for a preview: (timestamp, text, is_the_hit).
pub fn context(hit: &HistoryHit, radius: usize) -> Vec<(u64, String, bool)> {
    let Ok(f) = File::open(&hit.file) else { return Vec::new() };
    let lo = hit.line_no.saturating_sub(radius).max(1);
    let hi = hit.line_no + radius;
    BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .enumerate()
        .skip(lo)
        .take(hi - lo + 1)
        .filter_map(|(i, l)| {
            let (ts, text) = l.split_once('\t')?;
            Some((ts.parse().unwrap_or(0), text.to_string(), i == hit.line_no))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(input: &[u8]) -> Vec<String> {
        let mut b = LineBuilder::new();
        let mut p = Parser::new();
        p.advance(&mut b, input);
        b.commit_all();
        b.committed.into_iter().map(|(_, t)| t).collect()
    }

    #[test]
    fn strips_colors() {
        assert_eq!(lines(b"\x1b[31mred\x1b[0m text\r\nnext\r\n"), ["red text", "next"]);
    }

    #[test]
    fn carriage_return_overwrites() {
        assert_eq!(lines(b"10%\r50%\r100%\n"), ["100%"]);
    }

    #[test]
    fn redraws_replace_pending_lines() {
        // Draw a two-line box, move up two lines, redraw it: only the final frame is kept.
        let out = lines(b"before\n> frame 1\nstatus 1\n\x1b[2A\x1b[2K> frame 2\n\x1b[2Kstatus 2\nafter\n");
        assert_eq!(out, ["before", "> frame 2", "status 2", "after"]);
    }

    #[test]
    fn alt_screen_is_not_logged() {
        assert_eq!(lines(b"shell\n\x1b[?1049hvim stuff\n\x1b[?1049lback\n"), ["shell", "back"]);
    }

    #[test]
    fn secrets_stay_out() {
        redact("hunter2-xyz");
        assert_eq!(redacted("pw is hunter2-xyz!"), "pw is ••••••!");
        assert_eq!(redacted("nothing here"), "nothing here");
    }

    #[test]
    fn writes_and_searches_files() {
        let dir = std::env::temp_dir().join(format!("nterm-hist-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("1000-1-1-ubuntu.log"), "#nterm\tUbuntu\t1000\n1001\tcargo build\n1002\terror: oops\n1003\tok\n")
            .unwrap();
        fs::write(dir.join("2000-1-2-pwsh.log"), "#nterm\tPowerShell\t2000\n2001\tError: other\n").unwrap();

        let hits = search_in(&dir, "error", 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].profile, "PowerShell");
        assert_eq!(hits[1].text, "error: oops");
        // Smart case: capitals make it case-sensitive.
        assert_eq!(search_in(&dir, "Error", 10).len(), 1);

        let ctx = context(&hits[1], 1);
        assert_eq!(ctx.iter().map(|c| c.1.as_str()).collect::<Vec<_>>(), ["cargo build", "error: oops", "ok"]);
        assert!(ctx[1].2);
        fs::remove_dir_all(&dir).unwrap();
    }
}
