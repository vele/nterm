//! The command palette (Ctrl+Shift+P): every action, profile and tab, fuzzy-searchable.

use nterm_render::{CommandItem, Rgba};

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    NewTab(usize),
    GoToTab(usize),
    CloseTab,
    DuplicateTab,
    RenameTab,
    /// Set (or with None, clear) the active tab's name.
    NameTab(Option<String>),
    NextTab,
    PrevTab,
    Search,
    SearchHistory,
    Agents,
    /// The git side panel.
    GitPanel,
    CiPanel,
    /// Go to the next Claude session that needs you, or finished unseen.
    NextAttention,
    /// Ask for a task, then start Claude Code on it in a new git worktree.
    NewAgent,
    /// ...on this task, in this permission mode (`None`: Claude's own default).
    StartAgent(String, Option<String>),
    OpenGitHub,
    Copy,
    Paste,
    SelectAll,
    SplitRight,
    SplitDown,
    /// Trade places with the next pane.
    SwapPanes,
    ClosePane,
    ZoomPane,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Fullscreen,
    ClearScrollback,
    OpenConfig,
    InstallClaudeHooks,
    ReplayIntro,
    /// Switch to a built-in theme (previewed while selected).
    SetTheme(String),
    CopyLastOutput,
    OpenUrl(String),
    OpenFile(crate::links::FileTarget),
    CopyText(String),
    /// Paste this text (after the multi-line warning).
    PasteText(String),
    /// Label what's on screen; typing a label copies it (or opens it).
    QuickSelect,
    QuickOpen,
    CopyMode,
    /// Type into every pane of the tab at once (toggle).
    ToggleBroadcast,
    /// Pick a command typed earlier, in any tab.
    RecentCommands,
    /// Type this at the prompt, without running it.
    TypeText(String),
    /// Log in to Vault with this token.
    VaultToken(String),
    /// Open a tab with the secret being handed out in this variable.
    SecretEnv(String),
    /// Write the pane's scrollback to a text file.
    SaveScrollback,
    /// Ask for the active tab's color.
    PickTabColor,
    /// Color the active tab (an index into the tab colors), or clear it.
    SetTabColor(Option<usize>),
    ReopenTab,
    CloseOtherTabs,
    CloseTabsRight,
    /// Move the focused pane out of its split into a new tab.
    PaneToTab,
    ToggleReadOnly,
    /// Type this command and press Enter.
    RunCommand(String),
    /// The visual theme builder and switcher.
    ThemeBuilder,
}

#[derive(Debug, Clone)]
pub struct Command {
    pub label: String,
    pub hint: String,
    pub dot: Option<Rgba>,
    pub action: Action,
}

impl Command {
    pub fn new(label: impl Into<String>, hint: impl Into<String>, action: Action) -> Self {
        Self { label: label.into(), hint: hint.into(), dot: None, action }
    }
}

/// The fixed actions, after the per-profile and per-tab ones the caller adds.
pub fn actions() -> Vec<Command> {
    use Action::*;
    vec![
        Command::new("Search scrollback", "Ctrl+Shift+F", Search),
        Command::new("Search history (all tabs, past days)", "Ctrl+Shift+F, Tab", SearchHistory),
        Command::new("Claude sessions, agents and plan usage (side panel)", "Ctrl+Shift+A", Agents),
        Command::new("Git panel: changes, branches, commits, git commands", "Ctrl+Shift+G", GitPanel),
        Command::new("CI/CD panel: GitHub Actions runs and deployments", "", CiPanel),
        Command::new("Next Claude session that needs you or is done", "Ctrl+Shift+J", NextAttention),
        Command::new("New Claude agent in its own worktree", "Ctrl+Shift+N", NewAgent),
        Command::new("Open pull request / repo on GitHub", "", OpenGitHub),
        Command::new("Split pane right", "Ctrl+Shift+D", SplitRight),
        Command::new("Split pane down", "Ctrl+Shift+E", SplitDown),
        Command::new("Swap with the next pane", "Ctrl+Shift+S", SwapPanes),
        Command::new("Close pane", "Ctrl+Shift+W", ClosePane),
        Command::new("Zoom pane (toggle)", "Ctrl+Shift+Enter", ZoomPane),
        Command::new("Duplicate tab", "", DuplicateTab),
        Command::new("Rename tab", "double-click tab", RenameTab),
        Command::new("Close tab", "", CloseTab),
        Command::new("Reopen closed tab", "", ReopenTab),
        Command::new("Close other tabs", "", CloseOtherTabs),
        Command::new("Close tabs to the right", "", CloseTabsRight),
        Command::new("Color the tab…", "right-click tab", PickTabColor),
        Command::new("Move pane to a new tab", "", PaneToTab),
        Command::new("Make pane read-only (toggle)", "", ToggleReadOnly),
        Command::new("Next tab", "Ctrl+Tab", NextTab),
        Command::new("Previous tab", "Ctrl+Shift+Tab", PrevTab),
        Command::new("Quick select: copy a URL, path, hash, IP or number by its label", "Ctrl+Shift+Space", QuickSelect),
        Command::new("Open a link or file by its label", "Ctrl+Shift+O", QuickOpen),
        Command::new("Copy mode: select with the keyboard", "Ctrl+Shift+M", CopyMode),
        Command::new("Recent commands (all tabs)", "Ctrl+Shift+H", RecentCommands),
        Command::new("Broadcast typing to every pane in the tab (toggle)", "Ctrl+Shift+B", ToggleBroadcast),
        Command::new("Save the scrollback to a file", "", SaveScrollback),
        Command::new("Copy selection", "Ctrl+C", Copy),
        Command::new("Paste", "Ctrl+V", Paste),
        Command::new("Select all", "", SelectAll),
        Command::new("Copy last command's output", "", CopyLastOutput),
        Command::new("Copy shell integration for bash (paste at the end of ~/.bashrc)", "", CopyText(crate::marks::BASH.into())),
        Command::new("Copy shell integration for zsh (paste at the end of ~/.zshrc)", "", CopyText(crate::marks::ZSH.into())),
        Command::new("Theme builder: switch themes, edit colors, save your own", "Ctrl+Shift+,", ThemeBuilder),
        Command::new("Zoom in", "Ctrl+=", ZoomIn),
        Command::new("Zoom out", "Ctrl+-", ZoomOut),
        Command::new("Reset zoom", "Ctrl+0", ZoomReset),
        Command::new("Toggle full screen", "F11", Fullscreen),
        Command::new("Clear scrollback", "", ClearScrollback),
        Command::new("Open settings (config.toml)", "", OpenConfig),
        Command::new("Install Claude Code hooks", "", InstallClaudeHooks),
        Command::new("Replay intro", "", ReplayIntro),
    ]
}

/// Fuzzy-match `query` against `label`: every query char must appear in order
/// (case-insensitive; spaces in the query are ignored). Returns a score and the
/// matched char indices. Word starts and runs score higher.
pub fn fuzzy(query: &str, label: &str) -> Option<(i32, Vec<usize>)> {
    let q: Vec<char> = query.chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect();
    if q.is_empty() {
        return Some((0, Vec::new()));
    }
    let chars: Vec<char> = label.chars().collect();
    let lower: Vec<char> = chars.iter().map(|c| c.to_lowercase().next().unwrap_or(*c)).collect();
    let word_start = |i: usize| i == 0 || !chars[i - 1].is_alphanumeric() || (chars[i].is_uppercase() && chars[i - 1].is_lowercase());

    // Greedy, but prefer a word-start occurrence when one is ahead.
    let mut matched = Vec::with_capacity(q.len());
    let mut score = 0;
    let mut pos = 0;
    let mut prev: Option<usize> = None;
    for &qc in &q {
        let candidates: Vec<usize> = (pos..lower.len()).filter(|&i| lower[i] == qc).collect();
        let first = *candidates.first()?;
        let consecutive = prev.map(|p| p + 1);
        let pick = if Some(first) == consecutive {
            first
        } else {
            candidates.iter().copied().find(|&i| word_start(i)).unwrap_or(first)
        };
        score += 10;
        if Some(pick) == consecutive {
            score += 15;
        }
        if word_start(pick) {
            score += 20;
        }
        score -= (pick - pos) as i32;
        matched.push(pick);
        prev = Some(pick);
        pos = pick + 1;
    }
    score -= chars.len() as i32 / 8;
    Some((score, matched))
}

/// The commands matching `query`, best first, as (index into `commands`, view item).
pub fn filter(commands: &[Command], query: &str) -> Vec<(usize, CommandItem)> {
    let mut hits: Vec<(i32, usize, CommandItem)> = commands
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let (score, matched) = fuzzy(query, &c.label)?;
            Some((score, i, CommandItem { label: c.label.clone(), hint: c.hint.clone(), dot: c.dot, matched }))
        })
        .collect();
    // Stable: equal scores keep the list order.
    hits.sort_by_key(|h| std::cmp::Reverse(h.0));
    hits.into_iter().map(|(_, i, item)| (i, item)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsequence_with_word_starts() {
        let (_, m) = fuzzy("nt ubu", "New tab: Ubuntu").unwrap();
        assert_eq!(m, vec![0, 4, 9, 10, 11]);
        assert!(fuzzy("xyz", "New tab").is_none());
        assert!(fuzzy("", "anything").is_some());
    }

    #[test]
    fn ranks_better_matches_first() {
        let cmds = vec![
            Command::new("Clear scrollback", "", Action::ClearScrollback),
            Command::new("Search scrollback", "", Action::Search),
            Command::new("Close tab", "", Action::CloseTab),
        ];
        let hits = filter(&cmds, "close");
        assert_eq!(hits[0].0, 2);
        let hits = filter(&cmds, "search");
        assert_eq!(hits.len(), 1);
        assert_eq!(cmds[hits[0].0].action, Action::Search);
        assert_eq!(filter(&cmds, "").len(), 3);
    }
}
