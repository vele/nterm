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
fn starts_prompt<T: EventListener>(term: &Term<T>, line: Line) -> Option<u64> {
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
    let grid = term.grid();
    let all = prompts(term);
    let i = all.iter().rposition(|&(_, n)| signals.exit_code(n).is_some())?;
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
