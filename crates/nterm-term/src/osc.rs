//! A tiny scanner for the OSC sequences alacritty_terminal ignores but nterm uses:
//!
//! - `OSC 9;4;<state>;<percent>` — taskbar-style progress (Windows Terminal, ConEmu,
//!   Ghostty, and tools like winget and Claude Code emit it).
//! - `OSC 7;file://host/path` — the shell's current directory, for "new tab here".
//!
//! The scanner sees raw PTY bytes before the parser does and never changes them.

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
    pub progress: Option<Progress>,
    pub cwd: Option<String>,
    /// Payloads of `OSC 777;nterm-claude;...` (everything after `777;`), oldest first.
    /// Claude Code writes these on behalf of nterm's hooks (see the nterm-claude crate).
    /// The app drains this; it's capped so a pane nobody looks at can't grow it forever.
    pub claude: Vec<String>,
}

const MAX_OSC: usize = 1024;
/// Claude Code hook events carry JSON; it refuses sequences longer than this anyway.
const MAX_OSC_777: usize = 4096;
const MAX_QUEUED: usize = 512;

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
}

impl OscScanner {
    /// Feed bytes; returns true if `signals` changed.
    pub fn feed(&mut self, bytes: &[u8], signals: &mut Signals) -> bool {
        let mut changed = false;
        for &b in bytes {
            self.state = match (std::mem::take(&mut self.state), b) {
                (State::Ground, 0x1b) => State::Esc,
                (State::Ground, 0x9d) => self.start(), // 8-bit OSC
                (State::Ground, _) => State::Ground,
                (State::Esc, b']') => self.start(),
                (State::Esc, 0x1b) => State::Esc,
                (State::Esc, _) => State::Ground,
                (State::Osc, 0x07) | (State::Osc, 0x9c) => {
                    changed |= self.finish(signals);
                    State::Ground
                }
                (State::Osc, 0x1b) => State::OscEsc,
                (State::Osc, b) => {
                    let cap = if self.buf.starts_with(b"777;") { MAX_OSC_777 + 16 } else { MAX_OSC };
                    if self.buf.len() < cap {
                        self.buf.push(b);
                    }
                    State::Osc
                }
                (State::OscEsc, b'\\') => {
                    changed |= self.finish(signals);
                    State::Ground
                }
                // ESC inside an OSC that isn't ST aborts it; treat this ESC as a new start.
                (State::OscEsc, b']') => self.start(),
                (State::OscEsc, _) => State::Ground,
            };
        }
        changed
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
            return true;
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
        let mut s = OscScanner::default();
        let mut sig = Signals::default();
        for c in chunks {
            s.feed(c, &mut sig);
        }
        sig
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
