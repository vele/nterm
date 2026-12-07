//! Shell-integration marks in the grid: prompts are cells hyperlinked to
//! `nterm:prompt/<n>` (see `nterm_term::osc`), and each prompt's command's exit code
//! is in the pane's signals. From those: jumping between prompts, the ✓/✗ gutter,
//! and copying a command's output.

use alacritty_terminal::Term;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags;
use nterm_term::{PROMPT_URI, Signals};

/// Shell integration for bash, to paste at the end of ~/.bashrc: marks each prompt
/// and reports the last command's exit code. (Runs first in PROMPT_COMMAND so it sees
/// the real `$?`, and hands it on unchanged.)
pub const BASH: &str = r#"# nterm shell integration: jump between prompts, ✓/✗ per command, copy output
if [ "$TERM_PROGRAM" = nterm ]; then
  __nterm_prompt() {
    local s=$? c
    c=$(HISTTIMEFORMAT= builtin history 1)
    [ -n "$__nterm_last" ] && [ "$c" != "$__nterm_last" ] && printf '\e]133;D;%s\a' "$s"
    __nterm_last=${c:- }
    printf '\e]133;A\a'
    return $s
  }
  PROMPT_COMMAND="__nterm_prompt${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
  PS0="${PS0}\e]133;C\a"
fi
"#;

/// The same for zsh, for the end of ~/.zshrc.
pub const ZSH: &str = r#"# nterm shell integration: jump between prompts, ✓/✗ per command, copy output
if [[ $TERM_PROGRAM == nterm ]]; then
  __nterm_precmd() { local s=$?; [[ -n $__nterm_ran ]] && printf '\e]133;D;%s\a' $s; __nterm_ran=; printf '\e]133;A\a' }
  __nterm_preexec() { __nterm_ran=1; printf '\e]133;C\a' }
  precmd_functions=(__nterm_precmd $precmd_functions)
  preexec_functions+=(__nterm_preexec)
fi
"#;

/// The prompt number marked on `line`, if any.
pub fn prompt_at<T: EventListener>(term: &Term<T>, line: Line) -> Option<u64> {
    let grid = term.grid();
    if line < grid.topmost_line() || line > grid.bottommost_line() {
        return None;
    }
    (0..grid.columns()).find_map(|c| grid[Point::new(line, Column(c))].hyperlink()?.uri().strip_prefix(PROMPT_URI)?.parse().ok())
}

/// The first line of the prompt marked `n` on `line` (prompts can span lines).
pub fn starts_prompt<T: EventListener>(term: &Term<T>, line: Line) -> Option<u64> {
    let n = prompt_at(term, line)?;
    (prompt_at(term, line - 1) != Some(n)).then_some(n)
}

/// Every prompt, top to bottom: its first line and number.
pub fn prompts<T: EventListener>(term: &Term<T>) -> Vec<(Line, u64)> {
    let grid = term.grid();
    (grid.topmost_line().0..=grid.bottommost_line().0).map(Line).filter_map(|l| Some((l, starts_prompt(term, l)?))).collect()
}

/// The scroll that brings the previous (`up`) or next prompt to the top of the
/// screen, or None if there is none that way.
pub fn jump<T: EventListener>(term: &Term<T>, up: bool) -> Option<Scroll> {
    let grid = term.grid();
    let offset = grid.display_offset() as i32;
    let top = -offset;
    let target = if up {
        (grid.topmost_line().0..top).rev().map(Line).find(|&l| starts_prompt(term, l).is_some())?
    } else {
        match (top + 1..=0).map(Line).find(|&l| starts_prompt(term, l).is_some()) {
            Some(l) => l,
            None if offset > 0 => return Some(Scroll::Bottom),
            None => return None,
        }
    };
    Some(Scroll::Delta(-target.0 - offset))
}

/// Screen lines that start a prompt whose command has finished, with its exit code.
pub fn visible<T: EventListener>(term: &Term<T>, signals: &Signals, lines: usize) -> Vec<(usize, i32)> {
    if signals.exits.is_empty() {
        return Vec::new();
    }
    let offset = term.grid().display_offset() as i32;
    (0..lines)
        .filter_map(|i| {
            let n = starts_prompt(term, Line(i as i32 - offset))?;
            Some((i, signals.exit_code(n)?))
        })
        .collect()
}

/// The output of the last command that finished: from the line after it was typed
/// to the line before the next prompt.
pub fn last_output<T: EventListener>(term: &Term<T>, signals: &Signals) -> Option<String> {
    let all = prompts(term);
    let i = all.iter().rposition(|&(_, n)| signals.exit_code(n).is_some())?;
    output_of(term, &all, i)
}

/// The output of the command at `all[i]` (from [`prompts`]).
fn output_of<T: EventListener>(term: &Term<T>, all: &[(Line, u64)], i: usize) -> Option<String> {
    let grid = term.grid();
    let (first, n) = all[i];
    let cols = grid.columns();
    // The command line: the prompt's last line, plus any lines it wrapped onto.
    let mut line = first;
    while prompt_at(term, line + 1) == Some(n) {
        line += 1;
    }
    while line < grid.bottommost_line() && grid[Point::new(line, Column(cols - 1))].flags.contains(Flags::WRAPLINE) {
        line += 1;
    }
    let start = line + 1;
    let end = all.get(i + 1).map_or(grid.bottommost_line(), |&(l, _)| l - 1);
    if start > end {
        return None;
    }
    let text = term.bounds_to_string(Point::new(start, Column(0)), Point::new(end, Column(cols - 1)));
    let text = text.trim_end().to_string();
    (!text.is_empty()).then_some(text)
}

/// A command and what it printed, as one block (Warp's blocks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub prompt: u64,
    pub line: Line,
    pub command: Option<String>,
    pub output: Option<String>,
}

/// The block that `line` is in: its prompt, or the output under it.
pub fn block_at<T: EventListener>(term: &Term<T>, line: Line) -> Option<Block> {
    let all = prompts(term);
    let i = all.iter().rposition(|&(l, _)| l <= line)?;
    let (first, prompt) = all[i];
    Some(Block { prompt, line: first, command: command_text(term, first), output: output_of(term, &all, i) })
}

/// The line the prompt numbered `n` starts on, searching up from the bottom.
pub fn prompt_line<T: EventListener>(term: &Term<T>, n: u64) -> Option<Line> {
    let grid = term.grid();
    let mut line = grid.bottommost_line();
    while line >= grid.topmost_line() {
        if let Some(m) = prompt_at(term, line) {
            if m == n && prompt_at(term, line - 1) != Some(n) {
                return Some(line);
            }
            if m < n {
                return None;
            }
        }
        line -= 1;
    }
    None
}

/// The command typed at the prompt starting on `first`: what follows the prompt on its
/// last line (and lines that wrapped). Shells that don't mark where the prompt ends get
/// the text after the usual prompt characters (`$ `, `> `, `❯ `...).
pub fn command_text<T: EventListener>(term: &Term<T>, first: Line) -> Option<String> {
    let n = prompt_at(term, first)?;
    let grid = term.grid();
    let cols = grid.columns();
    let mut line = first;
    while prompt_at(term, line + 1) == Some(n) {
        line += 1;
    }
    let uri = format!("{PROMPT_URI}{n}");
    let mut text = String::new();
    let mut prompt_end = 0;
    loop {
        for c in 0..cols {
            let cell = &grid[Point::new(line, Column(c))];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            text.push(cell.c);
            if cell.hyperlink().is_some_and(|h| h.uri() == uri) {
                prompt_end = text.len();
            }
        }
        let wraps = grid[Point::new(line, Column(cols - 1))].flags.contains(Flags::WRAPLINE);
        if !wraps || line >= grid.bottommost_line() {
            break;
        }
        line += 1;
    }
    let after = text[prompt_end..].trim();
    let command = if !after.is_empty() {
        after.to_string()
    } else {
        // The whole line is the mark: split at the last prompt character.
        let line = text.trim_end();
        ["$ ", "# ", "% ", "> ", "❯ ", "➜ ", "λ ", "» "]
            .iter()
            .filter_map(|d| line.find(d).map(|i| i + d.len()))
            .min()
            .map_or(line, |i| &line[i..])
            .trim()
            .to_string()
    };
    (!command.is_empty()).then_some(command)
}

/// The command whose output is at the top of the screen, while its prompt is
/// scrolled out of view (for a sticky header).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub line: Line,
    pub prompt: u64,
    pub command: String,
    pub code: Option<i32>,
    pub duration: Option<std::time::Duration>,
}

pub fn header<T: EventListener>(term: &Term<T>, signals: &Signals) -> Option<Header> {
    let grid = term.grid();
    let offset = grid.display_offset() as i32;
    if offset == 0 || signals.prompts == 0 {
        return None;
    }
    let top = Line(-offset);
    if starts_prompt(term, top).is_some() {
        return None;
    }
    // Not too far: a screen far above any prompt shouldn't scan the whole scrollback.
    let floor = Line((top.0 - 5000).max(grid.topmost_line().0));
    let mut line = top - 1;
    while line >= floor {
        if let Some(prompt) = starts_prompt(term, line) {
            let command = command_text(term, line)?;
            return Some(Header { line, prompt, command, code: signals.exit_code(prompt), duration: signals.duration(prompt) });
        }
        line -= 1;
    }
    None
}

/// "850ms", "12.3s", "4m05s", "1h02m".
pub fn human_duration(d: std::time::Duration) -> String {
    let s = d.as_secs();
    match s {
        0 => format!("{}ms", d.as_millis()),
        1..60 => format!("{:.1}s", d.as_secs_f32()),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s / 60 % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::term::test::TermSize;
    use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
    use nterm_term::osc::OscScanner;

    /// A shell session with integration, through the scanner like real output.
    fn session(raw: &str, lines: usize) -> (Term<VoidListener>, Signals) {
        let mut term = Term::new(Config::default(), &TermSize::new(40, lines), VoidListener);
        let mut signals = Signals::default();
        let mut out = Vec::new();
        OscScanner::default().feed(raw.replace('\n', "\r\n").as_bytes(), &mut signals, &mut out);
        Processor::<StdSyncHandler>::new().advance(&mut term, &out);
        (term, signals)
    }

    const A: &str = "\x1b]133;A\x07";
    const B: &str = "\x1b]133;B\x07";

    fn prompt(code: Option<i32>) -> String {
        let d = code.map(|c| format!("\x1b]133;D;{c}\x07")).unwrap_or_default();
        format!("{d}{A}~ $ {B}")
    }

    #[test]
    fn finds_prompts_codes_and_output() {
        let raw = format!("{}ls\nCargo.toml\nsrc\n{}false\n{}", prompt(None), prompt(Some(0)), prompt(Some(1)));
        let (term, signals) = session(&raw, 10);
        let found = prompts(&term);
        assert_eq!(found.iter().map(|&(l, n)| (l.0, n)).collect::<Vec<_>>(), vec![(0, 1), (3, 2), (4, 3)]);
        assert_eq!(visible(&term, &signals, 10), vec![(0, 0), (3, 1)]);
        // The last finished command (false) printed nothing; ls before it did.
        assert_eq!(last_output(&term, &signals), None);
        let (term, signals) = session(&format!("{}ls\nCargo.toml\nsrc\n{}", prompt(None), prompt(Some(0))), 10);
        assert_eq!(last_output(&term, &signals).as_deref(), Some("Cargo.toml\nsrc"));
    }

    #[test]
    fn command_text_and_header() {
        let raw = format!("{}cargo build\n{}", prompt(None), prompt(Some(0)));
        let (term, _) = session(&raw, 10);
        assert_eq!(command_text(&term, Line(0)).as_deref(), Some("cargo build"));
        assert_eq!(prompt_line(&term, 2), Some(Line(1)));
        assert_eq!(prompt_line(&term, 7), None);
        // Without 133;B the whole line is the mark.
        let (term, _) = session(&format!("{A}me@box:~/src$ ls -la\n"), 5);
        assert_eq!(command_text(&term, Line(0)).as_deref(), Some("ls -la"));
        let (term, _) = session(&format!("{A}PS C:\\src> git status\n"), 5);
        assert_eq!(command_text(&term, Line(0)).as_deref(), Some("git status"));

        let mut raw = format!("{}make\n", prompt(None));
        for i in 0..30 {
            raw.push_str(&format!("line {i}\n"));
        }
        raw.push_str(&prompt(Some(2)));
        let (mut term, signals) = session(&raw, 8);
        assert_eq!(header(&term, &signals), None);
        term.scroll_display(Scroll::Delta(10));
        let h = header(&term, &signals).unwrap();
        assert_eq!((h.command.as_str(), h.code, h.prompt), ("make", Some(2), 1));
        term.scroll_display(Scroll::Top);
        assert_eq!(header(&term, &signals), None);
    }

    #[test]
    fn blocks() {
        let raw = format!("{}ls\nCargo.toml\nsrc\n{}false\n{}", prompt(None), prompt(Some(0)), prompt(Some(1)));
        let (term, _) = session(&raw, 10);
        let b = block_at(&term, Line(2)).unwrap();
        assert_eq!((b.prompt, b.command.as_deref(), b.output.as_deref()), (1, Some("ls"), Some("Cargo.toml\nsrc")));
        let b = block_at(&term, Line(3)).unwrap();
        assert_eq!((b.command.as_deref(), b.output), (Some("false"), None));
    }

    #[test]
    fn durations_read_well() {
        use std::time::Duration;
        assert_eq!(human_duration(Duration::from_millis(850)), "850ms");
        assert_eq!(human_duration(Duration::from_millis(12_340)), "12.3s");
        assert_eq!(human_duration(Duration::from_secs(245)), "4m05s");
        assert_eq!(human_duration(Duration::from_secs(3720)), "1h02m");
    }

    #[test]
    fn jumps_between_prompts() {
        let mut raw = String::new();
        for i in 0..6 {
            raw.push_str(&prompt(if i == 0 { None } else { Some(0) }));
            raw.push_str("cmd\n");
            for j in 0..5 {
                raw.push_str(&format!("out {i}.{j}\n"));
            }
        }
        raw.push_str(&prompt(Some(0)));
        let (mut term, _) = session(&raw, 8);
        // At the bottom: up goes to the latest prompt above the screen.
        let first = jump(&term, true).unwrap();
        term.scroll_display(first);
        let top = Line(-(term.grid().display_offset() as i32));
        assert!(starts_prompt(&term, top).is_some());
        term.scroll_display(jump(&term, true).unwrap());
        let higher = Line(-(term.grid().display_offset() as i32));
        assert!(higher < top && starts_prompt(&term, higher).is_some());
        // And back down.
        term.scroll_display(jump(&term, false).unwrap());
        assert_eq!(Line(-(term.grid().display_offset() as i32)), top);
        assert!(jump(&Term::new(Config::default(), &TermSize::new(10, 3), VoidListener), true).is_none());
    }
}
