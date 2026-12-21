//! A tiny scanner for the OSC sequences alacritty_terminal ignores but nterm uses:
//!
//! - `OSC 9;4;<state>;<percent>` — taskbar-style progress (Windows Terminal, ConEmu,
//!   Ghostty, and tools like winget and Claude Code emit it).
//! - `OSC 7;file://host/path` — the shell's current directory, for "new tab here".
//!
//! - `OSC 133;A/B/C/D` — shell integration marks (prompt start, prompt end, command
//!   start, command finished with its exit code).
//! - `OSC 777;notify;<title>;<body>` and `OSC 9;<text>` — desktop notifications
//!   (urxvt / Ghostty, and iTerm2 / Windows Terminal).
//!
//! The scanner sees raw PTY bytes before the parser does. It passes everything through
//! unchanged except `OSC 133`, which alacritty ignores: a prompt's start becomes an
//! `OSC 8` hyperlink to `nterm:prompt/<n>` that ends with the prompt, so the grid
//! itself remembers which cells are prompts, through scrolling and reflow. Exit codes
//! are kept here, by prompt number.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// Determinate progress, 0–100.
    Normal(u8),
    Error(u8),
    Paused(u8),
    /// Busy, with no percentage.
    Indeterminate,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Signals {
    /// Notifications a program asked for (title, body), oldest first; the app drains it.
    pub notifications: Vec<(String, String)>,
    /// When the command at the current prompt started: `133;C`, or Enter at the prompt
    /// (the app sets it then, for shells that don't send C). Cleared by the next prompt.
    pub command_started: Option<Instant>,
    /// How long finished commands ran, by prompt number (when the start was known).
    pub durations: VecDeque<(u64, Duration)>,
    pub progress: Option<Progress>,
    pub cwd: Option<String>,
    /// Payloads of `OSC 777;nterm-claude;...` (everything after `777;`), oldest first.
    /// Claude Code writes these on behalf of nterm's hooks (see the nterm-claude crate).
    /// The app drains this; it's capped so a pane nobody looks at can't grow it forever.
    pub claude: Vec<String>,
    /// Prompts marked by shell integration so far (0: the shell doesn't mark them).
    pub prompts: u64,
    /// Exit codes of finished commands, by the number of the prompt they were typed at.
    pub exits: VecDeque<(u64, i32)>,
    /// How many commands have ended. Unlike `prompts`, a prompt that's merely drawn
    /// again doesn't count, and unlike `exits`, a command whose shell gave no code does.
    pub finished: u64,
    /// How the first command to end after the last of those `claude` payloads ended: its
    /// exit code, if the shell gave one that can be trusted. `None` while none has: Claude
    /// Code, which runs as a command itself, may still be there.
    pub ended_since_claude: Option<Option<i32>>,
}

impl Signals {
    /// `stale`: `code` may be that of an earlier command.
    fn command_ended(&mut self, code: Option<i32>, stale: bool) {
        self.finished += 1;
        self.ended_since_claude.get_or_insert(code.filter(|_| !stale));
    }

    pub fn exit_code(&self, prompt: u64) -> Option<i32> {
        self.exits.iter().rev().find(|(p, _)| *p == prompt).map(|(_, c)| *c)
    }

    pub fn duration(&self, prompt: u64) -> Option<Duration> {
        self.durations.iter().rev().find(|(p, _)| *p == prompt).map(|(_, d)| *d)
    }

    /// A command is typed at the latest prompt and hasn't finished.
    pub fn at_prompt(&self) -> bool {
        self.prompts > 0 && self.exits.back().is_none_or(|&(p, _)| p != self.prompts)
    }
}

/// The URI prefix of the hyperlinks that mark prompts.
pub const PROMPT_URI: &str = "nterm:prompt/";
const CLOSE_LINK: &[u8] = b"\x1b]8;;\x1b\\";
const MAX_EXITS: usize = 4096;
/// An `OSC 133` is short; anything longer is passed through untouched.
const MAX_HELD: usize = 256;

const MAX_OSC: usize = 1024;
/// Claude Code hook events carry JSON; it refuses sequences longer than this anyway.
const MAX_OSC_777: usize = 4096;
const MAX_QUEUED: usize = 512;
const MAX_NOTIFICATIONS: usize = 16;

#[derive(Default)]
enum State {
    #[default]
    Ground,
    Esc,
    Osc,
    OscEsc,
}

#[derive(Default)]
pub struct OscScanner {
    state: State,
    buf: Vec<u8>,
    /// Raw bytes of a sequence that might be an `OSC 133`, held back until it's known.
    held: Vec<u8>,
    /// Whether the current sequence's bytes are being held (rather than passed on).
    holding: bool,
    /// A prompt-mark hyperlink is open.
    prompt_open: bool,
    /// The shell marks where its prompts end (`133;B`); without that, a mark ends at
    /// the end of the line.
    seen_b: bool,
    /// fish started the running command. When that is suspended, fish reports the
    /// exit code of the command before it.
    in_fish: bool,
}

impl OscScanner {
    /// Feed bytes, appending what the terminal should parse to `out` (the same bytes,
    /// with `OSC 133` turned into prompt marks). Returns true if `signals` changed.
    pub fn feed(&mut self, bytes: &[u8], signals: &mut Signals, out: &mut Vec<u8>) -> bool {
        let mut changed = false;
        for &b in bytes {
            self.state = match (std::mem::take(&mut self.state), b) {
                (State::Ground, 0x1b) => {
                    self.hold_start(b);
                    State::Esc
                }
                (State::Ground, b'\n') if self.prompt_open && !self.seen_b => {
                    out.extend_from_slice(CLOSE_LINK);
                    self.prompt_open = false;
                    out.push(b);
                    State::Ground
                }
                (State::Ground, b) => {
                    out.push(b);
                    State::Ground
                }
                (State::Esc, b']') => {
                    self.held.push(b);
                    self.start()
                }
                (State::Esc, 0x1b) => {
                    out.append(&mut self.held);
                    self.hold_start(b);
                    State::Esc
                }
                (State::Esc, b) => {
                    out.append(&mut self.held);
                    self.holding = false;
                    out.push(b);
                    State::Ground
                }
                // Only BEL and ESC \ end an OSC: 8-bit C1 bytes (0x9c, 0x9d) also occur
                // inside UTF-8 characters such as ✓ and ❯.
                (State::Osc, 0x07) => {
                    changed |= self.terminate(b, signals, out);
                    State::Ground
                }
                (State::Osc, 0x1b) => {
                    self.pass(b, out);
                    State::OscEsc
                }
                (State::Osc, b) => {
                    self.pass(b, out);
                    let cap = if self.buf.starts_with(b"777;") { MAX_OSC_777 + 16 } else { MAX_OSC };
                    if self.buf.len() < cap {
                        self.buf.push(b);
                    }
                    // Only an OSC 133 is held back; stop holding as soon as it isn't one.
                    if self.holding && ((self.buf.len() >= 4 && !self.buf.starts_with(b"133;")) || self.held.len() > MAX_HELD) {
                        out.append(&mut self.held);
                        self.holding = false;
                    }
                    State::Osc
                }
                (State::OscEsc, b'\\') => {
                    changed |= self.terminate(b, signals, out);
                    State::Ground
                }
                // ESC inside an OSC that isn't ST aborts it; this ESC starts the next one.
                (State::OscEsc, b']') => {
                    if self.holding {
                        let esc = self.held.pop();
                        out.append(&mut self.held);
                        self.held.extend(esc);
                        self.held.push(b);
                    } else {
                        out.push(b);
                    }
                    self.start()
                }
                (State::OscEsc, b) => {
                    out.append(&mut self.held);
                    self.holding = false;
                    out.push(b);
                    State::Ground
                }
            };
        }
        changed
    }

    fn hold_start(&mut self, b: u8) {
        self.held.clear();
        self.held.push(b);
        self.holding = true;
    }

    fn pass(&mut self, b: u8, out: &mut Vec<u8>) {
        if self.holding {
            self.held.push(b);
        } else {
            out.push(b);
        }
    }

    /// The sequence ended with `b` (BEL, or the `\` of ESC \).
    fn terminate(&mut self, b: u8, signals: &mut Signals, out: &mut Vec<u8>) -> bool {
        let (changed, replacement) = match self.prompt_mark(signals) {
            Some(r) => (true, Some(r)),
            None => (self.finish(signals), None),
        };
        match (self.holding, replacement) {
            (true, Some(r)) => {
                self.held.clear();
                out.extend_from_slice(&r);
            }
            (true, None) => {
                out.append(&mut self.held);
                out.push(b);
            }
            (false, _) => out.push(b),
        }
        self.holding = false;
        changed
    }

    /// For an `OSC 133`, what to give the terminal instead (possibly nothing).
    fn prompt_mark(&mut self, signals: &mut Signals) -> Option<Vec<u8>> {
        let rest = self.buf.strip_prefix(b"133;")?;
        let mut out = Vec::new();
        if self.prompt_open {
            out.extend_from_slice(CLOSE_LINK);
            self.prompt_open = false;
        }
        match rest.first() {
            Some(b'A') => {
                // Bash sends no D for a command its history leaves out (a repeat, say).
                if signals.command_started.take().is_some() {
                    signals.command_ended(None, false);
                }
                signals.prompts += 1;
                let n = signals.prompts;
                out.extend_from_slice(format!("\x1b]8;id=nterm{n};{PROMPT_URI}{n}\x1b\\").as_bytes());
                self.prompt_open = true;
            }
            Some(b'B') => self.seen_b = true,
            Some(b'C') if signals.prompts > 0 => {
                signals.command_started = Some(Instant::now());
                // Only fish names the command this way.
                self.in_fish = rest.windows(13).any(|w| w == b";cmdline_url=");
            }
            Some(b'D') if signals.prompts > 0 => {
                let started = signals.command_started.take();
                if let Some(started) = started {
                    if signals.durations.len() >= MAX_EXITS {
                        signals.durations.pop_front();
                    }
                    signals.durations.push_back((signals.prompts, started.elapsed()));
                }
                let code = std::str::from_utf8(&rest[1..]).ok().and_then(|r| r.trim_start_matches(';').split(';').next()?.trim().parse::<i32>().ok());
                if started.is_some() || code.is_some() {
                    signals.command_ended(code, std::mem::take(&mut self.in_fish));
                }
                if let Some(code) = code {
                    if signals.exits.len() >= MAX_EXITS {
                        signals.exits.pop_front();
                    }
                    signals.exits.push_back((signals.prompts, code));
                }
            }
            _ => {}
        }
        Some(out)
    }

    fn start(&mut self) -> State {
        self.buf.clear();
        State::Osc
    }

    fn finish(&mut self, signals: &mut Signals) -> bool {
        let Ok(text) = std::str::from_utf8(&self.buf) else { return false };
        if let Some(path) = text.strip_prefix("9;9;") {
            // Windows Terminal's cwd report: OSC 9;9;"C:\path" (quotes optional).
            let new = Some(path.trim_matches('"').to_string()).filter(|p| !p.is_empty());
            if new.is_some() && signals.cwd != new {
                signals.cwd = new;
                return true;
            }
            return false;
        }
        if let Some(rest) = text.strip_prefix("9;4;") {
            let new = parse_progress(rest);
            if signals.progress != new {
                signals.progress = new;
                return true;
            }
        } else if let Some(payload) = text.strip_prefix("777;").filter(|p| p.starts_with("nterm-claude;")) {
            if signals.claude.len() >= MAX_QUEUED {
                signals.claude.remove(0);
            }
            signals.claude.push(payload.to_string());
            signals.ended_since_claude = None;
            return true;
        } else if let Some(rest) = text.strip_prefix("777;notify;") {
            let (title, body) = rest.split_once(';').unwrap_or((rest, ""));
            return push_notification(signals, title, body);
        } else if let Some(body) = text.strip_prefix("9;").filter(|t| !is_conemu(t)) {
            return push_notification(signals, "", body);
        } else if let Some(url) = text.strip_prefix("7;") {
            let new = parse_cwd(url);
            if new.is_some() && signals.cwd != new {
                signals.cwd = new;
                return true;
            }
        }
        false
    }
}

fn push_notification(signals: &mut Signals, title: &str, body: &str) -> bool {
    let clean = |s: &str| s.chars().filter(|c| !c.is_control()).take(300).collect::<String>().trim().to_string();
    let (title, body) = (clean(title), clean(body));
    if title.is_empty() && body.is_empty() {
        return false;
    }
    if signals.notifications.len() >= MAX_NOTIFICATIONS {
        signals.notifications.remove(0);
    }
    signals.notifications.push((title, body));
    true
}

/// ConEmu's other `OSC 9;<n>;...` commands (9;4 progress, 9;9 cwd, ...), not a message.
fn is_conemu(t: &str) -> bool {
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && (digits == t.len() || t.as_bytes()[digits] == b';')
}

fn parse_progress(rest: &str) -> Option<Progress> {
    let mut parts = rest.split(';');
    let state: u8 = parts.next()?.trim().parse().ok()?;
    let pct = parts.next().and_then(|p| p.trim().parse::<u32>().ok()).unwrap_or(0).min(100) as u8;
    match state {
        1 => Some(Progress::Normal(pct)),
        2 => Some(Progress::Error(pct)),
        3 => Some(Progress::Indeterminate),
        4 => Some(Progress::Paused(pct)),
        _ => None, // 0 clears
    }
}

fn parse_cwd(url: &str) -> Option<String> {
    let path = url.strip_prefix("file://")?;
    // Drop the host part: file://host/path -> /path
    let path = &path[path.find('/')?..];
    Some(percent_decode(path))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(chunks: &[&[u8]]) -> Signals {
        scan_out(chunks).0
    }

    fn scan_out(chunks: &[&[u8]]) -> (Signals, Vec<u8>) {
        let mut s = OscScanner::default();
        let mut sig = Signals::default();
        let mut out = Vec::new();
        for c in chunks {
            s.feed(c, &mut sig, &mut out);
        }
        (sig, out)
    }

    #[test]
    fn passes_everything_else_through() {
        let input: &[u8] = b"plain \x1b[1mbold\x1b[0m \x1b]0;title\x07 \x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\ \x1b]9;4;1;5\x07 \x1b\x1b[A \xe2\x9d\xaf \xe2\x9c\x93 end";
        for split in 0..input.len() {
            let (a, b) = input.split_at(split);
            assert_eq!(scan_out(&[a, b]).1, input, "split at {split}");
        }
        let long = format!("\x1b]52;c;{}\x07", "QUJD".repeat(1000));
        assert_eq!(scan_out(&[long.as_bytes()]).1, long.as_bytes());
    }

    #[test]
    fn utf8_is_never_held_back() {
        // ❯ and ✓ contain the bytes of 8-bit OSC / ST; the prompt must show right away.
        let (_, out) = scan_out(&["~/src ❯ ".as_bytes()]);
        assert_eq!(out, "~/src ❯ ".as_bytes());
        assert_eq!(scan(&["\x1b]0;✓ done\x07".as_bytes(), b"\x1b]9;4;1;5\x07"]).progress, Some(Progress::Normal(5)));
    }

    #[test]
    fn prompt_marks() {
        let input: &[u8] = b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07out\r\n\x1b]133;D;2\x07\x1b]133;A\x1b\\$ \x1b]133;B\x07";
        let want = "\x1b]8;id=nterm1;nterm:prompt/1\x1b\\$ \x1b]8;;\x1b\\ls\r\nout\r\n\x1b]8;id=nterm2;nterm:prompt/2\x1b\\$ \x1b]8;;\x1b\\";
        for split in 0..input.len() {
            let (a, b) = input.split_at(split);
            let (sig, out) = scan_out(&[a, b]);
            assert_eq!(String::from_utf8_lossy(&out), want, "split at {split}");
            assert_eq!((sig.prompts, sig.exit_code(1), sig.exit_code(2)), (2, Some(2), None));
        }
    }

    #[test]
    fn prompt_marks_without_b_end_with_the_line() {
        let (sig, out) = scan_out(&[b"\x1b]133;D;0\x07\x1b]133;A\x07me@box:~$ ls\r\nfile\r\n"]);
        assert_eq!(String::from_utf8_lossy(&out), "\x1b]8;id=nterm1;nterm:prompt/1\x1b\\me@box:~$ ls\r\x1b]8;;\x1b\\\nfile\r\n");
        // The first D has no prompt before it to belong to.
        assert_eq!((sig.prompts, sig.exits.len()), (1, 0));
    }

    #[test]
    fn notifications() {
        let sig = scan(&[b"\x1b]777;notify;Build;done in 3s\x07\x1b]9;Tests passed\x1b\\\x1b]9;4;1;5\x07\x1b]9;12\x07"]);
        assert_eq!(sig.notifications, [("Build".to_string(), "done in 3s".to_string()), (String::new(), "Tests passed".to_string())]);
        assert_eq!(sig.progress, Some(Progress::Normal(5)));
    }

    #[test]
    fn command_durations() {
        let mut scanner = OscScanner::default();
        let mut sig = Signals::default();
        let mut out = Vec::new();
        scanner.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07", &mut sig, &mut out);
        assert!(sig.at_prompt());
        scanner.feed(b"sleep 1\r\n\x1b]133;C\x07", &mut sig, &mut out);
        assert!(sig.command_started.is_some());
        scanner.feed(b"\x1b]133;D;0\x07\x1b]133;A\x07$ ", &mut sig, &mut out);
        assert!(sig.duration(1).is_some());
        assert_eq!(sig.duration(2), None);
        assert!(sig.command_started.is_none());
        // Without C (and no Enter seen), there's no duration.
        scanner.feed(b"\x1b]133;D;1\x07\x1b]133;A\x07", &mut sig, &mut out);
        assert_eq!((sig.exit_code(2), sig.duration(2)), (Some(1), None));
    }

    #[test]
    fn how_the_command_after_claudes_last_word_ended() {
        let mut scanner = OscScanner::default();
        let mut sig = Signals::default();
        let mut ended = |bytes: &[u8]| {
            scanner.feed(bytes, &mut sig, &mut Vec::new());
            sig.ended_since_claude
        };
        // `claude` runs and says something; prompts drawn again end nothing.
        assert_eq!(ended(b"\x1b]133;A\x07$ \x1b]133;C\x07\x1b]777;nterm-claude;x\x07"), None);
        // It's gone. What runs later says nothing about it.
        assert_eq!(ended(b"\x1b]133;D;137\x07\x1b]133;A\x07$ "), Some(Some(137)));
        assert_eq!(ended(b"\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07$ "), Some(Some(137)));
        // Back again, then ended without a code: bash leaves out a repeated command's.
        assert_eq!(ended(b"\x1b]133;C\x07\x1b]777;nterm-claude;x\x07"), None);
        assert_eq!(ended(b"\x1b]133;A\x07$ "), Some(None));
        assert_eq!(ended(b"\x1b]777;nterm-claude;x\x07\x1b]133;A\x07$ "), None);
    }

    /// The marks of fish 4.0.2 around a command suspended with Ctrl+Z, after one that
    /// was killed.
    #[test]
    fn fish_does_not_say_how_a_command_ended() {
        let mut scanner = OscScanner::default();
        let mut sig = Signals::default();
        let mut feed = |bytes: &[u8]| {
            scanner.feed(bytes, &mut sig, &mut Vec::new());
            sig.clone()
        };
        feed(b"\x1b]133;A;special_key=1\x07> \x1b]133;C;cmdline_url=sleep%20100\x07\x1b]133;D;137\x07\x1b]133;A;special_key=1\x07> ");
        let sig = feed(b"\x1b]133;C;cmdline_url=claude\x07\x1b]777;nterm-claude;x\x07\x1b]133;D;137\x07\x1b]133;A;special_key=1\x07> ");
        assert_eq!((sig.ended_since_claude, sig.finished, sig.exit_code(2)), (Some(None), 2, Some(137)));
        // Another shell in the same pane does.
        let sig = feed(b"\x1b]133;C\x07\x1b]777;nterm-claude;x\x07\x1b]133;D;137\x07");
        assert_eq!(sig.ended_since_claude, Some(Some(137)));
    }

    #[test]
    fn counts_commands_that_ended() {
        let mut scanner = OscScanner::default();
        let mut sig = Signals::default();
        let mut feed = |bytes: &[u8]| {
            scanner.feed(bytes, &mut sig, &mut Vec::new());
            sig.finished
        };
        // The first prompt, and PowerShell drawing it again (a D with no code).
        assert_eq!(feed(b"\x1b]133;D\x07\x1b]133;A\x07$ \x1b]133;B\x07"), 0);
        assert_eq!(feed(b"\x1b]133;D\x07\x1b]133;A\x07$ \x1b]133;B\x07"), 0);
        // Started and ended; ended with only a code; started and then just a prompt.
        assert_eq!(feed(b"\x1b]133;C\x07"), 0);
        assert_eq!(feed(b"\x1b]133;D;0\x07\x1b]133;A\x07$ "), 1);
        assert_eq!(feed(b"\x1b]133;D;1\x07\x1b]133;A\x07$ "), 2);
        assert_eq!(feed(b"\x1b]133;C\x07\x1b]133;A\x07$ "), 3);
    }

    #[test]
    fn progress_bel() {
        assert_eq!(scan(&[b"hi\x1b]9;4;1;42\x07there"]).progress, Some(Progress::Normal(42)));
    }

    #[test]
    fn progress_st_split_across_reads() {
        assert_eq!(scan(&[b"\x1b]9;4", b";2;7\x1b", b"\\"]).progress, Some(Progress::Error(7)));
    }

    #[test]
    fn progress_clear_and_indeterminate() {
        assert_eq!(scan(&[b"\x1b]9;4;3;0\x07"]).progress, Some(Progress::Indeterminate));
        assert_eq!(scan(&[b"\x1b]9;4;1;50\x07\x1b]9;4;0;0\x07"]).progress, None);
    }

    #[test]
    fn cwd() {
        assert_eq!(
            scan(&[b"\x1b]7;file://box/home/me/my%20dir\x07"]).cwd.as_deref(),
            Some("/home/me/my dir")
        );
    }

    #[test]
    fn captures_claude_payloads() {
        let big = "A".repeat(3900);
        let input = format!("\x1b]777;nterm-claude;{big}\x07\x1b]777;notify;title;body\x07");
        let sig = scan(&[input.as_bytes()]);
        assert_eq!(sig.claude, vec![format!("nterm-claude;{big}")]);
    }

    #[test]
    fn windows_terminal_cwd() {
        assert_eq!(scan(&[b"\x1b]9;9;\"C:\\src\\app\"\x1b\\"]).cwd.as_deref(), Some(r"C:\src\app"));
    }

    #[test]
    fn ignores_other_osc() {
        let sig = scan(&[b"\x1b]0;title\x07\x1b]8;;http://x\x07"]);
        assert_eq!(sig, Signals::default());
    }
}
