//! The docked side panel: Claude Code sessions and their agents with your plan
//! usage (Ctrl+Shift+A), the git state of the focused pane's repository with
//! buttons for the usual git commands (Ctrl+Shift+G), and GitHub Actions runs
//! and deployments for the repositories open in panes.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use nterm_claude::{ClaudeSession, Status};
use nterm_git::GitHubRepo;
use nterm_git::actions::{RunState, Snapshot as Actions};
use nterm_git::cli::Snapshot;
use nterm_render::palette::{Palette, mix};
use nterm_render::{CLAUDE_COLOR, Rgba, SideHit, SideItem};

use crate::claude::ago;
use crate::usage::{Usage, resets};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Agents,
    Git,
    Ci,
    A32,
    Vault,
    Chat,
}

impl Tab {
    pub const ALL: [Tab; 6] = [Tab::Agents, Tab::Git, Tab::Ci, Tab::A32, Tab::Vault, Tab::Chat];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Agents => "Agents",
            Tab::Git => "Git",
            Tab::Ci => "CI",
            Tab::A32 => "a32",
            Tab::Vault => "Vault",
            Tab::Chat => "Chat",
        }
    }

    pub fn labels() -> Vec<String> {
        Self::ALL.iter().map(|t| t.label().to_string()).collect()
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }
}

/// What clicking a row or button does.
#[derive(Debug, Clone, PartialEq)]
pub enum Do {
    FocusPane(nterm_term::PaneId),
    /// Type this git command at the focused pane's prompt and run it.
    Run(String),
    /// Ask for a commit message, then commit.
    Commit,
    OpenUrl(String),
    Refresh,
    /// Show this repository (a folder inside the pane's directory) instead.
    PickRepo(String),
    /// Back to the pane's own directory.
    Unpin,
    /// Re-run a workflow run (only its failed jobs, or all).
    Rerun { repo: GitHubRepo, id: u64, failed_only: bool },
    CancelRun { repo: GitHubRepo, id: u64 },
    /// start, stop, restart or wake an agent-32 instance.
    A32 { id: String, verb: &'static str, name: String, jobs: usize },
    /// Open a tab running `a32 shell` / `a32 chat` on the instance.
    A32Shell(String),
    A32Chat(String),
    /// A Vault folder ("…/") or secret.
    VaultOpen(String),
    /// Ask for a Vault token.
    VaultLogin,
    SecretCopy(crate::vault::Which),
    /// Ask for a variable name, then open a tab with the secret in it.
    SecretEnv(crate::vault::Which),
    /// Open (Some) or close a LastPass folder.
    LpFolder(Option<String>),
    LpSelect(Option<String>),
    /// Open a shell tab with this typed at the prompt, not run.
    TypeInNewTab(String),
    /// Ask for a Telegram login step or a message.
    TgAsk(crate::telegram::Ask),
    TgOpen(i64),
    /// Load the open chat's earlier messages.
    TgOlder,
    TgClose,
    TgLogOut,
    /// Put the keyboard in the message box.
    TgType,
}

#[derive(Default)]
pub struct SidePanel {
    pub tab: Tab,
    pub scroll: usize,
    pub hover: Option<SideHit>,
    /// Typing goes to the chat's message box instead of the pane.
    pub typing: bool,
    /// The chat list's scroll, kept while a chat is open.
    pub list_scroll: usize,
    /// The newest message when last drawn, to keep the view still when more arrive.
    pub newest: Option<i32>,
}

/// Rows plus what each row and button does.
#[derive(Default)]
pub struct Content {
    pub items: Vec<SideItem>,
    pub rows: Vec<Option<Do>>,
    pub buttons: Vec<Vec<Option<Do>>>,
    /// Items pinned at the top.
    pub header: usize,
    /// Anchored to the bottom, like a chat.
    pub from_bottom: bool,
    /// A message box at the bottom, with this placeholder.
    pub composer: Option<String>,
    /// The message each item shows, in a chat.
    pub msg: Vec<Option<i32>>,
}

impl Content {
    fn push(&mut self, item: SideItem, action: Option<Do>) {
        self.items.push(item);
        self.rows.push(action);
        self.buttons.push(Vec::new());
        self.msg.push(None);
    }

    /// Items after the last one showing message `id` (all of them if it's gone).
    pub fn after(&self, id: i32) -> usize {
        match self.msg.iter().rposition(|m| *m == Some(id)) {
            Some(i) => self.items.len() - 1 - i,
            None => 0,
        }
    }

    fn line(&mut self, indent: u8, spans: Vec<(String, Rgba, bool)>, action: Option<Do>) {
        let clickable = action.is_some();
        self.push(SideItem::Line { spans, indent, clickable }, action);
    }

    fn buttons(&mut self, bs: Vec<(&str, Option<Do>)>) {
        self.items.push(SideItem::Buttons(bs.iter().map(|(l, a)| (l.to_string(), a.is_some())).collect()));
        self.rows.push(None);
        self.buttons.push(bs.into_iter().map(|(_, a)| a).collect());
        self.msg.push(None);
    }

    /// What a click on `hit` does.
    pub fn action(&self, hit: SideHit) -> Option<Do> {
        match hit {
            SideHit::Row(i) => self.rows.get(i).cloned().flatten(),
            SideHit::Button(i, j) => self.buttons.get(i).and_then(|b| b.get(j)).cloned().flatten(),
            SideHit::Composer => self.composer.as_ref().map(|_| Do::TgType),
            _ => None,
        }
    }
}

/// One Claude session to list: its pane, the tab's title, the session.
pub struct AgentRow<'a> {
    pub pane: nterm_term::PaneId,
    pub tab: String,
    pub session: &'a ClaudeSession,
}

fn s(t: impl Into<String>, c: Rgba) -> (String, Rgba, bool) {
    (t.into(), c, false)
}

fn b(t: impl Into<String>, c: Rgba) -> (String, Rgba, bool) {
    (t.into(), c, true)
}

fn since(now: SystemTime, t: SystemTime) -> String {
    ago(now.duration_since(t).unwrap_or_default())
}

pub fn agents(p: &Palette, usage: &Usage, sessions: &[AgentRow], now: SystemTime) -> Content {
    let fg = p.foreground;
    let muted = mix(p.chrome, fg, 0.5);
    let warn = p.colors[3];
    let mut c = Content::default();

    c.push(SideItem::Section("PLAN USAGE".into()), None);
    for l in &usage.limits {
        let color = if l.percent >= 90.0 { p.colors[1] } else if l.percent >= 70.0 { warn } else { p.accent };
        let mut text = format!("{:.0}%", l.percent);
        if let Some(at) = l.resets_at {
            text.push_str(&format!(" · {}", resets(at)));
        }
        c.push(SideItem::Bar { label: l.label.clone(), value: l.percent / 100.0, text, color }, Some(Do::Refresh));
    }
    match (&usage.error, usage.fetched_at) {
        (Some(e), _) => c.line(0, vec![s(e.clone(), warn)], Some(Do::Refresh)),
        (None, None) => c.line(0, vec![s("Fetching usage…", muted)], None),
        (None, Some(at)) if usage.limits.is_empty() => c.line(0, vec![s(format!("No limits in play · checked {} ago", since(now, at)), muted)], Some(Do::Refresh)),
        (None, Some(at)) => c.line(0, vec![s(format!("checked {} ago · click to refresh", since(now, at)), muted)], Some(Do::Refresh)),
    }

    c.push(SideItem::Gap, None);
    c.push(SideItem::Section(format!("SESSIONS ({})", sessions.len())), None);
    if sessions.is_empty() {
        c.line(0, vec![s("No Claude Code sessions.", muted)], None);
        c.line(0, vec![s("Run claude in a tab and it shows up here.", muted)], None);
    }
    for row in sessions {
        let x = row.session;
        let (glyph, color) = match x.status {
            Status::Working => ("✳", CLAUDE_COLOR),
            Status::WaitingForInput => ("●", warn),
            Status::Idle => ("○", muted),
            Status::Ended => ("✕", muted),
        };
        let title = x.title.clone().unwrap_or_else(|| row.tab.clone());
        let mut head = vec![b(format!("{glyph} "), color), b(title.clone(), fg)];
        if !same_title(&title, &row.tab) {
            head.push(s(format!("  {}", row.tab), muted));
        }
        c.line(0, head, Some(Do::FocusPane(row.pane)));

        // What it's doing (or what it needs).
        let doing = match x.status {
            Status::WaitingForInput => x.attention.clone().unwrap_or_else(|| "needs your input".into()),
            _ => {
                let a = x.activity();
                if a.is_empty() { x.status.label().to_string() } else { a }
            }
        };
        let doing_color = if x.status == Status::WaitingForInput { warn } else { fg };
        c.line(2, vec![s(doing, doing_color), s(format!(" · {}", since(now, x.status_since)), muted)], Some(Do::FocusPane(row.pane)));

        let mut facts = Vec::new();
        if let Some(m) = x.model_name() {
            facts.push(m);
        }
        if let Some(cost) = x.total_cost_usd {
            facts.push(format!("${cost:.2}"));
        }
        if let Some(pct) = x.context_percent {
            facts.push(format!("{pct:.0}% context"));
        }
        if let Some(mode) = x.permission_mode.as_deref().filter(|m| *m != "default") {
            facts.push(mode.to_string());
        }
        facts.push(format!("up {}", since(now, x.started_at)));
        c.line(2, vec![s(facts.join(" · "), muted)], None);
        if let Some(prompt) = &x.last_prompt {
            c.line(2, vec![s(format!("“{prompt}”"), muted)], None);
        }
        if let Some(err) = &x.last_error {
            c.line(2, vec![s(format!("✕ {err}"), p.colors[1])], None);
        }
        for t in &x.running_tools {
            c.line(2, vec![s("▸ ", CLAUDE_COLOR), s(t.description.clone(), fg), s(format!(" · {}", since(now, t.started_at)), muted)], None);
        }
        // Agents, running first, like Claude Code's own list.
        let mut subs: Vec<_> = x.subagents.iter().collect();
        subs.sort_by_key(|a| (a.finished, std::cmp::Reverse(a.started_at)));
        let shown = subs.iter().filter(|a| !a.finished).count().max(3).min(subs.len());
        for a in subs.iter().take(shown) {
            let kind = a.subagent_type.clone().unwrap_or_else(|| "agent".into());
            let desc = a.description.clone().unwrap_or_default();
            let bg = if a.background { " (background)" } else { "" };
            if a.finished {
                let took = a.finished_at.and_then(|f| f.duration_since(a.started_at).ok()).unwrap_or_default();
                c.line(2, vec![s("✓ ", p.colors[2]), s(format!("{kind}{bg}  "), muted), s(desc, muted), s(format!(" · done in {}", ago(took)), muted)], None);
            } else {
                c.line(2, vec![s("◯ ", CLAUDE_COLOR), b(format!("{kind}{bg}  "), fg), s(desc, fg), s(format!(" · {}", since(now, a.started_at)), muted)], None);
                if let Some(act) = &a.activity {
                    c.line(4, vec![s(format!("└ {act}"), muted)], None);
                }
            }
        }
        if subs.len() > shown {
            c.line(2, vec![s(format!("+{} earlier agents", subs.len() - shown), muted)], None);
        }
        c.push(SideItem::Gap, None);
    }
    c
}

/// The git panel for one repository.
pub struct GitInfo<'a> {
    pub status: Option<&'a nterm_git::RepoStatus>,
    pub snap: Option<&'a Result<Snapshot, String>>,
    /// The focused pane is at a shell prompt, so commands can run there.
    pub ready: bool,
    pub loading: bool,
    /// The directory shown, and whether it was picked rather than the pane's own.
    pub dir: Option<&'a str>,
    pub pinned: bool,
    /// Repositories inside `dir`, when it isn't one itself.
    pub repos: &'a [String],
}

pub fn git(p: &Palette, g: &GitInfo) -> Content {
    let fg = p.foreground;
    let muted = mix(p.chrome, fg, 0.5);
    let mut c = Content::default();
    let run = |cmd: &str| g.ready.then(|| Do::Run(cmd.to_string()));

    if g.pinned {
        c.line(0, vec![s("↩ back to the pane's folder", p.accent)], Some(Do::Unpin));
    }
    let Some(snap) = g.snap else {
        c.push(SideItem::Section("GIT".into()), None);
        let msg = if g.loading { "Reading the repository…" } else { "The focused pane isn't in a git repository." };
        c.line(0, vec![s(msg, muted)], None);
        return c;
    };
    let snap = match snap {
        Ok(s) => s,
        Err(_) if !g.repos.is_empty() => {
            // A folder of repositories (like ~/src): offer them.
            let dir = g.dir.unwrap_or("This folder");
            c.push(SideItem::Section("GIT".into()), None);
            c.line(0, vec![s(format!("{} isn't a repository. Repositories in it:", short(dir)), muted)], None);
            let sep = if dir.contains('\\') && !dir.starts_with('/') { '\\' } else { '/' };
            for name in g.repos {
                let full = format!("{}{sep}{name}", dir.trim_end_matches(['/', '\\']));
                c.line(0, vec![s("▸ ", p.accent), s(name.clone(), fg)], Some(Do::PickRepo(full)));
            }
            return c;
        }
        Err(e) => {
            c.push(SideItem::Section("GIT".into()), None);
            if let Some(d) = g.dir {
                c.line(0, vec![s(short(d), muted)], None);
            }
            for l in e.lines().take(4) {
                c.line(0, vec![s(l.to_string(), muted)], None);
            }
            c.line(0, vec![s("click to retry", p.accent)], Some(Do::Refresh));
            return c;
        }
    };

    let name = g.status.map(|r| r.name.clone()).or_else(|| g.dir.and_then(|d| d.rsplit(['/', '\\']).find(|p| !p.is_empty())).map(str::to_string)).unwrap_or_else(|| "repository".into());
    c.push(SideItem::Section(name.to_uppercase()), None);
    let mut head = vec![s("⎇ ", p.accent), b(snap.branch.clone(), fg)];
    if snap.ahead > 0 {
        head.push(s(format!("  ↑{}", snap.ahead), p.colors[2]));
    }
    if snap.behind > 0 {
        head.push(s(format!("  ↓{}", snap.behind), p.colors[3]));
    }
    if let Some(u) = &snap.upstream {
        head.push(s(format!("  {u}"), muted));
    }
    c.line(0, head, None);
    if let Some(pr) = g.status.and_then(|r| r.pr.as_ref()) {
        let checks = g.status.and_then(|r| r.checks.as_ref()).map_or(String::new(), |ch| match ch.state {
            nterm_git::CheckState::Passing => format!(" · ✓ {} checks pass", ch.passed),
            nterm_git::CheckState::Failing => format!(" · ✗ {} failing", ch.failed),
            nterm_git::CheckState::Pending => format!(" · ● {} running", ch.pending),
            nterm_git::CheckState::None => String::new(),
        });
        c.line(0, vec![s(format!("#{} ", pr.number), p.colors[2]), s(pr.title.clone(), fg), s(checks, muted)], Some(Do::OpenUrl(pr.url.clone())));
    }
    if !g.ready {
        c.line(0, vec![s("Buttons run at a shell prompt: this pane is busy.", p.colors[3])], None);
    }
    let dirty = !snap.changes.is_empty();
    let repo_url = g.status.and_then(|r| r.remote.as_ref()).map(|r| format!("https://github.com/{}/{}", r.owner, r.repo));
    c.push(SideItem::Gap, None);
    c.buttons(vec![
        ("Fetch", run("git fetch --prune")),
        ("Pull", run("git pull --ff-only")),
        ("Push", run("git push")),
        ("Status", run("git status")),
        ("Diff", run("git diff")),
        ("Log", run("git log --oneline --graph --decorate -n 30")),
        ("Commit…", (g.ready && dirty).then_some(Do::Commit)),
        ("Stash", (g.ready && dirty).then(|| Do::Run("git stash push -u".into()))),
        ("Pop", (g.ready && snap.stashes > 0).then(|| Do::Run("git stash pop".into()))),
        ("GitHub", repo_url.map(Do::OpenUrl)),
        ("↻", Some(Do::Refresh)),
    ]);

    c.push(SideItem::Gap, None);
    c.push(SideItem::Section(format!("CHANGES ({})", snap.changes.len())), None);
    if !dirty {
        c.line(0, vec![s("Working tree clean", muted)], None);
    }
    for ch in snap.changes.iter().take(40) {
        let color = match ch.code.trim() {
            "??" => p.colors[2],
            c if c.contains('D') => p.colors[1],
            c if c.contains('A') => p.colors[2],
            _ => p.colors[3],
        };
        let diff = if ch.code == "??" { None } else { run(&format!("git diff HEAD -- {}", quote(&ch.path))) };
        c.line(0, vec![s(format!("{} ", ch.code.replace(' ', "·")), color), s(ch.path.clone(), fg)], diff);
    }
    if snap.changes.len() > 40 {
        c.line(0, vec![s(format!("+{} more", snap.changes.len() - 40), muted)], None);
    }

    c.push(SideItem::Gap, None);
    c.push(SideItem::Section("BRANCHES".into()), None);
    for br in &snap.branches {
        let current = *br == snap.branch;
        let spans = if current { vec![s("● ", p.accent), b(br.clone(), fg)] } else { vec![s("  ", muted), s(br.clone(), fg)] };
        c.line(0, spans, (!current).then(|| run(&format!("git switch {}", quote(br)))).flatten());
    }

    c.push(SideItem::Gap, None);
    c.push(SideItem::Section("RECENT COMMITS".into()), None);
    for (sha, subject, when) in &snap.commits {
        c.line(0, vec![s(format!("{sha} "), p.colors[3]), s(subject.clone(), fg), s(format!(" · {when}"), muted)], run(&format!("git show --stat {sha}")));
    }
    if snap.stashes > 0 {
        c.line(0, vec![s(format!("{} stash entr{}", snap.stashes, if snap.stashes == 1 { "y" } else { "ies" }), muted)], None);
    }
    c
}

/// GitHub Actions runs and deployments of `actions.repos`, led by the focused
/// pane's repository (`here`, None when it isn't in one): its branch, pull
/// request, checks and the runs on that branch.
pub fn ci(p: &Palette, actions: &Actions, here: Option<&nterm_git::RepoStatus>, now: SystemTime) -> Content {
    let fg = p.foreground;
    let muted = mix(p.chrome, fg, 0.5);
    let (green, red, yellow) = (p.colors[2], p.colors[1], p.colors[3]);
    let mut c = Content::default();
    let mark = |st: RunState| match st {
        RunState::Success => ("✓", green),
        RunState::Failure => ("✕", red),
        RunState::Running => ("●", yellow),
        RunState::Waiting => ("○", yellow),
        RunState::Queued => ("○", muted),
        RunState::Cancelled => ("✕", muted),
        RunState::Skipped => ("–", muted),
    };
    let took = |from: Option<SystemTime>, to: SystemTime| from.and_then(|f| to.duration_since(f).ok()).map(ago);

    // The focused split first: what it's on and how that branch is doing.
    c.push(SideItem::Section("THIS PANE".into()), None);
    match here {
        None => c.line(0, vec![s("Not in a git repository.", muted)], None),
        Some(here) => {
            let branch = match &here.head {
                nterm_git::Head::Branch(b) => Some(b.as_str()),
                nterm_git::Head::Detached(_) => None,
            };
            let home = here.remote.as_ref().map(|r| match branch {
                Some(br) => format!("https://github.com/{}/{}/actions?query=branch%3A{}", r.owner, r.repo, br),
                None => format!("https://github.com/{}/{}/actions", r.owner, r.repo),
            });
            let mut spans = vec![b(here.name.clone(), fg), s(format!("  {}", here.head.label()), p.accent)];
            match &here.remote {
                Some(r) => spans.push(s(format!("  {}/{}", r.owner, r.repo), muted)),
                None => spans.push(s("  not on GitHub", muted)),
            }
            c.line(0, spans, home.clone().map(Do::OpenUrl));
            if let Some(pr) = &here.pr {
                let draft = if pr.draft { " (draft)" } else { "" };
                c.line(2, vec![s(format!("#{}{draft} ", pr.number), p.accent), s(pr.title.clone(), fg)], Some(Do::OpenUrl(pr.url.clone())));
            }
            if let Some(ch) = &here.checks {
                let mut parts: Vec<(String, Rgba)> = Vec::new();
                if ch.failed > 0 {
                    parts.push((format!("✕ {} failed", ch.failed), red));
                }
                if ch.pending > 0 {
                    parts.push((format!("● {} running", ch.pending), yellow));
                }
                if ch.passed > 0 {
                    parts.push((format!("✓ {} passed", ch.passed), green));
                }
                if !parts.is_empty() {
                    let mut spans = Vec::new();
                    for (i, (t, col)) in parts.into_iter().enumerate() {
                        spans.push(s(if i == 0 { t } else { format!(" · {t}") }, col));
                    }
                    let open = here.pr.as_ref().map(|pr| format!("{}/checks", pr.url)).or(home.clone());
                    c.line(2, spans, open.map(Do::OpenUrl));
                }
            }
            if let (Some(remote), Some(br)) = (&here.remote, branch) {
                let runs: Vec<_> = actions.repos.iter().filter(|r| r.repo == *remote).flat_map(|r| r.runs.iter()).filter(|r| r.branch == br).take(3).collect();
                if runs.is_empty() && actions.repos.iter().any(|r| r.repo == *remote && r.fetched_at.is_some()) {
                    c.line(2, vec![s(format!("No recent runs on {br}."), muted)], home.clone().map(Do::OpenUrl));
                }
                for run in runs {
                    let (g, color) = mark(run.state);
                    let mut facts = vec![run.workflow.clone()];
                    if let Some(t) = took(run.updated_at, now) {
                        facts.push(format!("{t} ago"));
                    }
                    c.line(2, vec![s(format!("{g} "), color), s(run.title.clone(), fg), s(format!("  {}", facts.join(" · ")), muted)], Some(Do::OpenUrl(run.url.clone())));
                }
            }
            if let Some(e) = &here.github_error {
                c.line(2, vec![s(e.clone(), yellow)], None);
            }
        }
    }
    c.push(SideItem::Gap, None);

    // Listed repositories with nothing to show stay out of the way.
    let shown: Vec<_> = actions.repos.iter().filter(|r| !r.discovered || r.error.is_some() || !r.runs.is_empty() || !r.deployments.is_empty()).collect();
    if shown.is_empty() {
        c.push(SideItem::Section("ALL REPOSITORIES".into()), None);
        if actions.busy {
            c.line(0, vec![s("Asking GitHub…", muted)], None);
        } else {
            if let Some(e) = &actions.discover_error {
                c.line(0, vec![s(e.clone(), yellow)], Some(Do::Refresh));
            }
            let none = if actions.discover { "No workflow runs in your recently pushed repositories." } else { "No GitHub repository open in a pane." };
            c.line(0, vec![s(none, muted)], None);
            c.line(0, vec![s("cd into one, or list repos under [panels] ci_repos.", muted)], None);
        }
        return c;
    }
    if let Some(n) = &actions.note {
        c.line(0, vec![s(n.clone(), p.accent)], None);
    }

    // Everything running, across repositories, first.
    let running: Vec<_> = actions.repos.iter().flat_map(|r| r.runs.iter().filter(|x| x.state.active()).map(move |x| (r, x))).collect();
    let deploying: Vec<_> = actions.repos.iter().flat_map(|r| r.deployments.iter().filter(|d| matches!(d.state.as_str(), "in_progress" | "queued" | "pending")).map(move |d| (r, d))).collect();
    if !running.is_empty() || !deploying.is_empty() {
        c.push(SideItem::Section(format!("IN PROGRESS ({})", running.len() + deploying.len())), None);
        for (repo, run) in &running {
            let (g, color) = mark(run.state);
            let open = Some(Do::OpenUrl(run.url.clone()));
            c.line(0, vec![b(format!("{g} "), color), b(format!("{} #{}", run.workflow, run.number), fg), s(format!("  {}", repo.repo.repo), muted)], open.clone());
            c.line(2, vec![s(run.title.clone(), fg)], open.clone());
            let mut facts = vec![run.branch.clone(), run.event.clone()];
            if let Some(t) = took(run.started_at, now) {
                facts.push(t);
            }
            if run.state == RunState::Waiting {
                facts.push("waiting for approval".into());
            }
            c.line(2, vec![s(facts.join(" · "), muted)], open.clone());
            for job in &run.jobs {
                let (g, color) = mark(job.state);
                let mut spans = vec![s(format!("{g} "), color), s(job.name.clone(), if job.state.active() { fg } else { muted })];
                if job.state.active() || job.state == RunState::Failure {
                    if let Some(step) = &job.step {
                        spans.push(s(format!(" · {step}"), muted));
                    }
                    if job.steps > 0 && job.state.active() {
                        spans.push(s(format!(" ({}/{})", job.steps_done, job.steps), muted));
                    }
                }
                c.line(4, spans, open.clone());
            }
            c.buttons(vec![("Cancel", Some(Do::CancelRun { repo: repo.repo.clone(), id: run.id })), ("Open", open)]);
        }
        for (repo, d) in &deploying {
            c.line(0, vec![b("● ", yellow), b(format!("deploy {}", d.environment), fg), s(format!("  {}", repo.repo.repo), muted)], d.url.clone().map(Do::OpenUrl));
            let mut facts = vec![format!("{}@{}", d.reference, d.sha), d.state.replace('_', " ")];
            if let Some(t) = took(d.created_at, now) {
                facts.push(t);
            }
            c.line(2, vec![s(facts.join(" · "), muted)], d.url.clone().map(Do::OpenUrl));
        }
        c.push(SideItem::Gap, None);
    }

    for repo in shown {
        c.push(SideItem::Section(repo.slug().to_uppercase()), Some(Do::OpenUrl(format!("https://github.com/{}/actions", repo.slug()))));
        if let Some(e) = &repo.error {
            c.line(0, vec![s(e.clone(), yellow)], Some(Do::Refresh));
        }
        let done: Vec<_> = repo.runs.iter().filter(|r| !r.state.active()).collect();
        if done.is_empty() && repo.error.is_none() && !repo.runs.iter().any(|r| r.state.active()) {
            c.line(0, vec![s("No workflow runs.", muted)], None);
        }
        let mut offered = Vec::new();
        // Fewer for repositories that aren't open in a pane, so the open ones lead.
        for run in done.iter().take(if repo.discovered { 3 } else { 6 }) {
            let (g, color) = mark(run.state);
            let open = Some(Do::OpenUrl(run.url.clone()));
            c.line(0, vec![b(format!("{g} "), color), b(run.workflow.clone(), fg), s(format!("  {}", run.title), muted)], open.clone());
            let mut facts = vec![run.branch.clone()];
            if let Some(t) = took(run.updated_at, now) {
                facts.push(format!("{t} ago"));
            }
            if let Some(t) = run.updated_at.and_then(|z| took(run.started_at, z)) {
                facts.push(format!("took {t}"));
            }
            c.line(2, vec![s(facts.join(" · "), muted)], open.clone());
            // A re-run for the newest run of each workflow, when it failed.
            let key = (run.workflow.clone(), run.branch.clone());
            if !offered.contains(&key) {
                if matches!(run.state, RunState::Failure | RunState::Cancelled) {
                    let rerun = |failed_only| Some(Do::Rerun { repo: repo.repo.clone(), id: run.id, failed_only });
                    let mut bs = vec![("Re-run", rerun(false))];
                    if run.state == RunState::Failure {
                        bs.insert(0, ("Re-run failed", rerun(true)));
                    }
                    c.buttons(bs);
                }
                offered.push(key);
            }
        }
        if !repo.deployments.is_empty() {
            c.line(0, vec![b("Deployments", muted)], None);
            for d in &repo.deployments {
                let color = match d.state.as_str() {
                    "success" => green,
                    "failure" | "error" => red,
                    "inactive" => muted,
                    _ => yellow,
                };
                let g = if d.state == "inactive" { "○" } else { "●" };
                let mut facts = vec![format!("{}@{}", d.reference, d.sha), d.state.replace('_', " ")];
                if let Some(t) = took(d.created_at, now) {
                    facts.push(format!("{t} ago"));
                }
                c.line(2, vec![s(format!("{g} "), color), b(d.environment.clone(), fg), s(format!("  {}", facts.join(" · ")), muted)], d.url.clone().map(Do::OpenUrl));
            }
        }
        c.push(SideItem::Gap, None);
    }
    if let Some(e) = &actions.discover_error {
        c.line(0, vec![s(e.clone(), yellow)], Some(Do::Refresh));
    }
    let checked = actions.repos.iter().filter_map(|r| r.fetched_at).min();
    let footer = match (actions.busy, checked) {
        (true, _) => "Asking GitHub…".to_string(),
        (false, Some(at)) => format!("checked {} ago · click to refresh", since(now, at)),
        (false, None) => "click to refresh".into(),
    };
    c.line(0, vec![s(footer, muted)], Some(Do::Refresh));
    c
}

/// agent-32 instances: state, load, what runs on them.
pub fn a32(p: &Palette, fleet: &crate::a32::Fleet, now: SystemTime) -> Content {
    let fg = p.foreground;
    let muted = mix(p.chrome, fg, 0.5);
    let (green, red, yellow) = (p.colors[2], p.colors[1], p.colors[3]);
    let mut c = Content::default();
    let dash = (!fleet.base.is_empty()).then(|| Do::OpenUrl(fleet.base.clone()));
    c.push(SideItem::Section(fleet.workspace.as_deref().map_or_else(|| "AGENT-32".to_string(), |w| format!("AGENT-32 · {}", w.to_uppercase()))), dash.clone());
    let mut money = Vec::new();
    if let Some(b) = &fleet.balance {
        money.push(format!("balance {b}"));
    }
    if let Some(sp) = &fleet.spend {
        money.push(format!("spending {sp}"));
    }
    if !money.is_empty() {
        c.line(0, vec![s(money.join(" · "), muted)], dash.clone());
    }
    if let Some(n) = &fleet.note {
        c.line(0, vec![s(n.clone(), p.accent)], None);
    }
    if let Some(e) = &fleet.error {
        for l in e.lines().take(3) {
            c.line(0, vec![s(l.to_string(), yellow)], Some(Do::Refresh));
        }
    }
    if fleet.instances.is_empty() && fleet.error.is_none() {
        c.line(0, vec![s(if fleet.fetched_at.is_none() { "Asking agent-32…" } else { "No instances." }, muted)], None);
    }
    for i in &fleet.instances {
        c.push(SideItem::Gap, None);
        let (g, color) = match i.status.as_str() {
            _ if i.suspended => ("●", red),
            "running" => ("●", green),
            "asleep" | "stopped" => ("○", muted),
            "error" | "failed" => ("●", red),
            _ => ("●", yellow),
        };
        let mut status = i.status.clone();
        if !i.message.is_empty() {
            status.push_str(&format!(" ({})", i.message));
        }
        if i.suspended {
            status.push_str(" · suspended");
        }
        c.line(0, vec![b(format!("{g} "), color), b(i.name.clone(), fg), s(format!("  {} · {status}", i.plan), muted)], None);
        if let Some((used, limit)) = i.cpu.filter(|(_, l)| *l > 0.0) {
            let v = (used / limit) as f32;
            c.push(SideItem::Bar { label: "CPU".into(), value: v, text: format!("{used:.1} of {limit:.0} cores"), color: load_color(p, v) }, None);
        }
        if let Some((used, limit)) = i.memory.filter(|(_, l)| *l > 0.0) {
            let v = (used / limit) as f32;
            let gb = |b: f64| b / 1_073_741_824.0;
            c.push(SideItem::Bar { label: "Memory".into(), value: v, text: format!("{:.1} of {:.0} GB", gb(used), gb(limit)), color: load_color(p, v) }, None);
        }
        let (agents, execs): (Vec<_>, Vec<_>) = i.jobs.iter().partition(|j| j.kind != "exec");
        for j in agents.iter().take(6) {
            let took = j.started_at.map(|t| format!(" · {}", since(now, t))).unwrap_or_default();
            let model = j.model.as_ref().map(|m| format!(" · {m}")).unwrap_or_default();
            c.line(2, vec![s("✳ ", CLAUDE_COLOR), b(format!("{}  ", j.kind), fg), s(j.what.clone(), fg), s(format!("{model}{took}"), muted)], None);
        }
        for j in execs.iter().take(2) {
            let took = j.started_at.map(|t| format!(" · {}", since(now, t))).unwrap_or_default();
            c.line(2, vec![s("▸ ", muted), s(j.what.clone(), muted), s(took, muted)], None);
        }
        if execs.len() > 2 {
            c.line(2, vec![s(format!("+{} more commands", execs.len() - 2), muted)], None);
        }
        if i.running() && i.jobs.is_empty() {
            let idle = i.last_active.map(|t| format!(" · active {} ago", since(now, t))).unwrap_or_default();
            c.line(2, vec![s(format!("idle{idle}"), muted)], None);
        }
        let verb = |v: &'static str| Some(Do::A32 { id: i.id.clone(), verb: v, name: i.name.clone(), jobs: i.jobs.len() });
        let mut bs = vec![("Shell", Some(Do::A32Shell(i.id.clone()))), ("Chat", Some(Do::A32Chat(i.id.clone())))];
        match i.status.as_str() {
            "running" => bs.extend([("Restart", verb("restart")), ("Stop", verb("stop"))]),
            "asleep" => bs.push(("Wake", verb("wake"))),
            "stopped" => bs.push(("Start", verb("start"))),
            _ => {}
        }
        c.buttons(bs);
    }
    c.push(SideItem::Gap, None);
    let footer = match (fleet.busy, fleet.fetched_at) {
        (true, _) => "Asking agent-32…".to_string(),
        (false, Some(at)) => format!("checked {} ago · click to refresh", since(now, at)),
        (false, None) => "click to refresh".into(),
    };
    c.line(0, vec![s(footer, muted)], Some(Do::Refresh));
    c
}

/// HashiCorp Vault and LastPass. Values are never shown, only used.
pub fn vault(p: &Palette, x: &crate::vault::Secrets) -> Content {
    use crate::vault::Which;
    let fg = p.foreground;
    let muted = mix(p.chrome, fg, 0.5);
    let yellow = p.colors[3];
    let mut c = Content::default();
    let v = &x.vault;

    c.push(SideItem::Section("HASHICORP VAULT".into()), None);
    let mut head = Vec::new();
    if let Some(a) = &v.addr {
        head.push(a.trim_start_matches("https://").to_string());
    }
    if let Some(who) = &v.identity {
        head.push(who.clone());
    }
    if !head.is_empty() {
        c.line(0, vec![s(head.join(" · "), muted)], Some(Do::Refresh));
    }
    if let Some(e) = &v.error {
        for l in e.lines().take(3) {
            c.line(0, vec![s(l.to_string(), yellow)], Some(Do::Refresh));
        }
    }
    if v.needs_login {
        if v.error.is_none() {
            c.line(0, vec![s("No Vault token (VAULT_TOKEN or ~/.vault-token).", muted)], None);
        }
        c.buttons(vec![("Log in with a token", Some(Do::VaultLogin))]);
    } else if v.addr.is_some() && v.error.is_none() || !v.keys.is_empty() {
        if !v.path.is_empty() {
            let trimmed = v.path.trim_end_matches('/');
            let parent = trimmed.rfind('/').map_or(String::new(), |i| trimmed[..=i].to_string());
            c.line(0, vec![s("↩ ", p.accent), b(v.path.clone(), fg)], Some(Do::VaultOpen(parent)));
        } else if v.keys.is_empty() {
            c.line(0, vec![s("No KV secrets engines this token can see.", muted)], None);
        }
        for k in &v.keys {
            let full = format!("{}{k}", v.path);
            if k.ends_with('/') {
                c.line(1, vec![s("▸ ", p.accent), s(k.clone(), fg)], Some(Do::VaultOpen(full)));
                continue;
            }
            let open = v.open.as_ref().filter(|(path, _)| *path == full);
            c.line(1, vec![s(if open.is_some() { "▾ " } else { "  " }, p.accent), b(k.clone(), fg)], Some(Do::VaultOpen(full.clone())));
            for field in open.map(|(_, f)| f.as_slice()).unwrap_or_default() {
                let which = Which::Vault { path: full.clone(), field: field.clone() };
                c.line(4, vec![s(field.clone(), fg), s("  ••••••••", muted)], None);
                c.buttons(vec![("Copy", Some(Do::SecretCopy(which.clone()))), (&format!("Env ${}", which.env_name(None)), Some(Do::SecretEnv(which)))]);
            }
        }
    }

    c.push(SideItem::Gap, None);
    c.push(SideItem::Section("LASTPASS".into()), None);
    let lp = &x.lastpass;
    match lp.installed {
        None => c.line(0, vec![s("Looking for lpass…", muted)], None),
        Some(false) => {
            c.line(0, vec![s(if cfg!(windows) { "The lpass CLI isn't installed in WSL." } else { "The lpass CLI isn't installed." }, muted)], None);
            c.buttons(vec![("Install lastpass-cli", Some(Do::TypeInNewTab("sudo apt install -y lastpass-cli".into())))]);
        }
        Some(true) if !lp.logged_in => {
            c.line(0, vec![s("Not logged in to LastPass.", muted)], None);
            c.buttons(vec![("Log in", Some(Do::TypeInNewTab("lpass login --trust ".into()))), ("Check again", Some(Do::Refresh))]);
        }
        Some(true) => {
            if let Some(e) = &lp.error {
                c.line(0, vec![s(e.clone(), yellow)], Some(Do::Refresh));
            }
            let mut folders: Vec<&str> = lp.entries.iter().map(|e| e.2.as_str()).collect();
            folders.dedup();
            for f in folders {
                let n = lp.entries.iter().filter(|e| e.2 == f).count();
                let is_open = lp.folder.as_deref() == Some(f);
                let label = if f.is_empty() { "(no folder)" } else { f };
                let toggle = Do::LpFolder(if is_open { None } else { Some(f.to_string()) });
                c.line(0, vec![s(if is_open { "▾ " } else { "▸ " }, p.accent), s(label.to_string(), fg), s(format!("  {n}"), muted)], Some(toggle));
                if !is_open {
                    continue;
                }
                for (id, name, _) in lp.entries.iter().filter(|e| e.2 == f) {
                    let selected = lp.selected.as_deref() == Some(id.as_str());
                    c.line(2, vec![s(name.clone(), if selected { fg } else { mix(muted, fg, 0.5) })], Some(Do::LpSelect(if selected { None } else { Some(id.clone()) })));
                    if selected {
                        let w = |field| Which::LastPass { id: id.clone(), field };
                        let env = format!("Env ${}", w("password").env_name(Some(name)));
                        c.buttons(vec![
                            ("Copy password", Some(Do::SecretCopy(w("password")))),
                            ("Copy user", Some(Do::SecretCopy(w("username")))),
                            (&env, Some(Do::SecretEnv(w("password")))),
                        ]);
                    }
                }
            }
            if lp.entries.is_empty() && lp.error.is_none() {
                c.line(0, vec![s("The vault is empty.", muted)], None);
            }
        }
    }
    c.push(SideItem::Gap, None);
    c.line(0, vec![s("Copies clear in 30 s · hidden on screen", muted)], None);
    if x.busy {
        c.line(0, vec![s("Working…", muted)], None);
    }
    c
}

/// Telegram: logging in, the chat list, or one chat. `cols` is the panel's text width.
pub fn telegram(p: &Palette, v: &crate::telegram::View, cols: usize) -> Content {
    use crate::telegram::{Ask, Stage};
    let fg = p.foreground;
    let muted = mix(p.chrome, fg, 0.5);
    let mut c = Content::default();
    let title = match &v.me {
        Some(me) => format!("TELEGRAM · {}", me.to_uppercase()),
        None => "TELEGRAM".into(),
    };
    c.push(SideItem::Section(title), None);
    if let Some(e) = &v.error {
        for l in wrap(e, cols).into_iter().take(4) {
            c.line(0, vec![s(l, p.colors[3])], Some(Do::Refresh));
        }
    }
    let say = |c: &mut Content, text: &str| {
        for l in wrap(text, cols) {
            c.line(0, vec![s(l, muted)], None);
        }
    };
    match &v.stage {
        Stage::NoApp => {
            say(&mut c, "Chat as yourself, right here. Telegram asks apps like nterm for an API id and hash: get yours at my.telegram.org, under API development tools (any app name works).");
            c.buttons(vec![("Get an API id", Some(Do::OpenUrl("https://my.telegram.org/apps".into()))), ("Enter it", Some(Do::TgAsk(Ask::ApiId)))]);
        }
        Stage::Connecting => say(&mut c, "Connecting to Telegram…"),
        Stage::NeedPhone => {
            say(&mut c, "Log in with your phone number. Telegram sends a code to your other devices.");
            c.buttons(vec![("Log in", Some(Do::TgAsk(Ask::Phone)))]);
        }
        Stage::NeedCode => {
            say(&mut c, "Telegram sent you a login code (look in the Telegram app).");
            c.buttons(vec![("Enter the code", Some(Do::TgAsk(Ask::Code))), ("Different number", Some(Do::TgAsk(Ask::Phone)))]);
        }
        Stage::NeedPassword(hint) => {
            let hint = if hint.is_empty() { String::new() } else { format!(" (hint: {hint})") };
            say(&mut c, &format!("Your account has a two-step verification password{hint}."));
            c.buttons(vec![("Enter the password", Some(Do::TgAsk(Ask::Password)))]);
        }
        Stage::Ready => match &v.open {
            Some((_, name)) => {
                // Pinned: the way back and who you're talking to.
                c.items.clear();
                c.rows.clear();
                c.buttons.clear();
                c.msg.clear();
                c.line(0, vec![s("← ", p.accent), b(name.clone(), fg), s("  all chats", muted)], Some(Do::TgClose));
                c.push(SideItem::Gap, None);
                if let Some(e) = &v.error {
                    for l in wrap(e, cols).into_iter().take(3) {
                        c.line(0, vec![s(l, p.colors[3])], Some(Do::Refresh));
                    }
                }
                c.header = c.items.len();
                c.from_bottom = true;
                c.composer = Some("Message… (Enter sends, Shift+Enter new line, Esc back to the terminal)".into());
                if v.loading_older {
                    c.line(0, vec![s("Loading earlier messages…", muted)], None);
                } else if v.more {
                    c.line(0, vec![s("↑ earlier messages", p.accent)], Some(Do::TgOlder));
                } else if !v.messages.is_empty() {
                    c.line(0, vec![s("The start of the chat.", muted)], None);
                }
                if v.messages.is_empty() {
                    say(&mut c, if v.busy { "Loading…" } else { "No messages yet. Say hi." });
                }
                let mut prev: Option<&crate::telegram::Message> = None;
                for m in &v.messages {
                    let new_day = prev.is_none_or(|p| day(p.at) != day(m.at));
                    if new_day {
                        c.push(SideItem::Gap, None);
                        let label = format!(" {} ", day_label(m.at));
                        let side = cols.saturating_sub(label.chars().count()) / 2;
                        c.line(0, vec![s(format!("{}{label}{}", "─".repeat(side), "─".repeat(side)), muted)], None);
                    }
                    // A name and time only where the sender changes or a while has passed.
                    let grouped = !new_day && prev.is_some_and(|p| p.from == m.from && m.at - p.at < 5 * 60);
                    if !grouped {
                        if !new_day {
                            c.push(SideItem::Gap, None);
                        }
                        let who = if m.me { p.accent } else { CLAUDE_COLOR };
                        c.line(0, vec![b(m.from.clone(), who), s(format!("  {}", hm(m.at)), muted)], None);
                        c.msg[c.items.len() - 1] = Some(m.id);
                    }
                    for l in wrap(&m.text, cols.saturating_sub(2)) {
                        c.line(2, vec![s(l, fg)], None);
                        c.msg[c.items.len() - 1] = Some(m.id);
                    }
                    prev = Some(m);
                }
            }
            None => {
                if v.chats.is_empty() {
                    say(&mut c, if v.busy { "Loading chats…" } else { "No chats." });
                }
                for ch in &v.chats {
                    let open = Some(Do::TgOpen(ch.key));
                    let mut head = vec![b(ch.name.clone(), fg)];
                    if ch.unread > 0 {
                        head.push(b(format!("  {}", ch.unread), p.accent));
                    }
                    if ch.last_at > 0 {
                        head.push(s(format!("  {}", clock(ch.last_at)), muted));
                    }
                    c.line(0, head, open.clone());
                    if !ch.last.is_empty() {
                        c.line(2, vec![s(ch.last.clone(), if ch.unread > 0 { fg } else { muted })], open);
                    }
                }
                c.push(SideItem::Gap, None);
                c.buttons(vec![("Refresh", Some(Do::Refresh)), ("Log out", Some(Do::TgLogOut))]);
            }
        },
    }
    c
}

fn local(at: i64) -> Option<chrono::DateTime<chrono::Local>> {
    use chrono::TimeZone;
    chrono::Local.timestamp_opt(at, 0).single()
}

fn day(at: i64) -> Option<chrono::NaiveDate> {
    local(at).map(|t| t.date_naive())
}

fn hm(at: i64) -> String {
    local(at).map(|t| t.format("%H:%M").to_string()).unwrap_or_default()
}

/// Today, Yesterday, or the date.
fn day_label(at: i64) -> String {
    let Some(d) = day(at) else { return String::new() };
    let today = chrono::Local::now().date_naive();
    if d == today {
        "Today".into()
    } else if today.pred_opt() == Some(d) {
        "Yesterday".into()
    } else {
        local(at).map(|t| t.format("%a %b %d").to_string()).unwrap_or_default()
    }
}

/// Today's messages by time, older ones by date.
fn clock(at: i64) -> String {
    use chrono::TimeZone;
    let Some(t) = chrono::Local.timestamp_opt(at, 0).single() else { return String::new() };
    if t.date_naive() == chrono::Local::now().date_naive() { t.format("%H:%M").to_string() } else { t.format("%b %d %H:%M").to_string() }
}

/// Word-wrap to `width` columns (long words are cut).
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut out = Vec::new();
    for para in text.lines() {
        let mut line = String::new();
        for word in para.split(' ') {
            let mut word = word.to_string();
            loop {
                let need = if line.is_empty() { word.chars().count() } else { line.chars().count() + 1 + word.chars().count() };
                if need <= width {
                    if !line.is_empty() {
                        line.push(' ');
                    }
                    line.push_str(&word);
                    break;
                }
                if !line.is_empty() {
                    out.push(std::mem::take(&mut line));
                    continue;
                }
                // A word longer than the line.
                let head: String = word.chars().take(width).collect();
                word = word.chars().skip(width).collect();
                out.push(head);
                if word.is_empty() {
                    break;
                }
            }
        }
        out.push(line);
    }
    while out.last().is_some_and(String::is_empty) && out.len() > 1 {
        out.pop();
    }
    out
}

fn load_color(p: &Palette, v: f32) -> Rgba {
    if v >= 0.9 {
        p.colors[1]
    } else if v >= 0.7 {
        p.colors[3]
    } else {
        p.accent
    }
}

/// A path with the home directory as ~.
fn short(path: &str) -> String {
    for prefix in ["/home/", "/Users/"] {
        if let Some(rest) = path.strip_prefix(prefix) {
            return match rest.find('/') {
                Some(i) => format!("~{}", &rest[i..]),
                None => "~".into(),
            };
        }
    }
    path.to_string()
}

/// Quote a path or name for any shell nterm runs (POSIX shells, PowerShell, cmd):
/// plain names stay bare, others get double quotes.
pub fn quote(s: &str) -> String {
    if s.chars().all(|c| c.is_alphanumeric() || "-_./:@+=,".contains(c)) {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('"', "\\\""))
    }
}

/// A directory and the WSL distro it's in.
pub type Target = (String, Option<String>);

/// Git state for the panel, read on a background thread.
#[derive(Default)]
pub struct GitPanel {
    /// (cwd, distro) the snapshot is for.
    pub target: Option<(String, Option<String>)>,
    pub snap: Option<Result<Snapshot, String>>,
    pub fetched: Option<Instant>,
    pub busy: bool,
    /// A repository picked inside the pane's folder: (the pane's target then, the repo's path).
    pub pinned: Option<(Option<Target>, String)>,
    /// Repositories inside the target when it isn't one.
    pub repos: Vec<String>,
}

impl GitPanel {
    pub fn is_pinned(&self) -> bool {
        self.pinned.is_some()
    }
}

/// Refresh when the target changed or every few seconds; `done` runs after.
pub fn refresh_git(panel: &Arc<Mutex<GitPanel>>, target: Option<(String, Option<String>)>, force: bool, done: impl FnOnce() + Send + 'static) {
    let Ok(mut g) = panel.lock() else { return };
    if g.busy {
        return;
    }
    // A picked repository holds while the pane stays where it was.
    let target = match &g.pinned {
        Some((base, dir)) if *base == target => target.map(|(_, distro)| (dir.clone(), distro)),
        Some(_) => {
            g.pinned = None;
            target
        }
        None => target,
    };
    let changed = g.target != target;
    if changed {
        g.snap = None;
        g.target = target.clone();
    }
    let stale = g.fetched.is_none_or(|t| t.elapsed() > Duration::from_secs(5));
    let Some((cwd, distro)) = target else { return };
    if !(changed || stale || force) {
        return;
    }
    g.busy = true;
    drop(g);
    let panel = panel.clone();
    std::thread::Builder::new()
        .name("git-panel".into())
        .spawn(move || {
            let snap = nterm_git::cli::snapshot(&cwd, distro.as_deref());
            let repos = match &snap {
                Err(e) if e.contains("not a git repository") => repos_in(&cwd, distro.as_deref()),
                _ => Vec::new(),
            };
            if let Ok(mut g) = panel.lock() {
                if g.target.as_ref() == Some(&(cwd, distro)) {
                    g.snap = Some(snap);
                    g.repos = repos;
                }
                g.fetched = Some(Instant::now());
                g.busy = false;
            }
            done();
        })
        .ok();
}

/// Folders directly inside `dir` that are git repositories, sorted.
fn repos_in(dir: &str, distro: Option<&str>) -> Vec<String> {
    let host = nterm_git::host_path(dir, distro);
    let mut out: Vec<String> = std::fs::read_dir(host)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join(".git").exists())
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect();
    out.sort_by_key(|n| n.to_lowercase());
    out.truncate(60);
    out
}

/// Whether a tab's title only repeats the session's: Claude Code titles the tab with
/// the session's name behind a status glyph or spinner ("✳ Fix login", "◑ Fix login").
fn same_title(session: &str, tab: &str) -> bool {
    let bare = |t: &str| t.trim_start_matches(|c: char| c.is_whitespace() || (!c.is_ascii() && !c.is_alphanumeric())).trim().to_lowercase();
    let tab = bare(tab);
    tab.is_empty() || tab == bare(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_titles_that_repeat_the_session() {
        assert!(same_title("status % (Branch)", "◑ status % (Branch)"));
        assert!(same_title("All available CI jobs", "✳ All available CI jobs"));
        assert!(same_title("Fix login", "⠂ Fix login"));
        assert!(same_title("Fix login", "Fix login"));
        assert!(!same_title("Fix login", "~/src/app"));
        assert!(!same_title("Fix login", "(Fix) login"));
    }

    #[test]
    fn chat_view() {
        use crate::telegram::{Message, Stage, View};
        let p = Palette::from_theme(&nterm_config::Theme::default());
        let now = chrono::Local::now().timestamp();
        let m = |id, from: &str, at| Message { id, from: from.into(), me: from == "You", text: format!("msg {id}"), at };
        let mut v = View { stage: Stage::Ready, open: Some((1, "Maria".into())), more: true, ..View::default() };
        v.messages = vec![m(1, "Maria", now - 600), m(2, "Maria", now - 590), m(3, "You", now - 500)];
        let c = telegram(&p, &v, 40);
        assert!(c.from_bottom && c.composer.is_some());
        // The way back is pinned; earlier messages load from the first scrolling row.
        assert_eq!(c.rows[0], Some(Do::TgClose));
        assert_eq!(c.rows[c.header], Some(Do::TgOlder));
        // Maria's two messages share one name line.
        let names = c.items.iter().filter(|i| matches!(i, SideItem::Line { spans, .. } if spans[0].0 == "Maria")).count();
        assert_eq!(names, 1);
        assert_eq!(c.after(3), 0);
        assert_eq!(c.after(2), 3);
        assert_eq!(c.action(SideHit::Composer), Some(Do::TgType));
    }

    #[test]
    fn ci_runs() {
        use nterm_git::actions::{Job, RepoActions, Run};
        let p = Palette::from_theme(&nterm_config::Theme::default());
        let repo = GitHubRepo { owner: "vele".into(), repo: "nterm".into() };
        let run = |id, state| Run {
            id,
            workflow: "CI".into(),
            title: "0.9.3".into(),
            branch: "main".into(),
            event: "push".into(),
            actor: "vele".into(),
            number: id,
            state,
            url: format!("https://x/{id}"),
            started_at: None,
            updated_at: None,
            jobs: vec![Job { name: "build".into(), state, step: Some("cargo build".into()), steps_done: 2, steps: 5 }],
        };
        let actions = Actions {
            repos: vec![
                RepoActions { repo: repo.clone(), runs: vec![run(9, RunState::Running), run(8, RunState::Failure), run(7, RunState::Failure)], deployments: Vec::new(), error: None, fetched_at: None, discovered: false },
                // Listed but with nothing to show: left out.
                RepoActions { repo: GitHubRepo { owner: "vele".into(), repo: "quiet".into() }, runs: Vec::new(), deployments: Vec::new(), error: None, fetched_at: None, discovered: true },
            ],
            busy: false,
            note: None,
            discover: true,
            discover_error: None,
        };
        let c = ci(&p, &actions, None, SystemTime::now());
        let buttons: Vec<Do> = c.buttons.iter().flatten().flatten().cloned().collect();
        // Cancel for the running one; re-runs only for the newest failure.
        assert!(buttons.contains(&Do::CancelRun { repo: repo.clone(), id: 9 }));
        assert!(buttons.contains(&Do::Rerun { repo: repo.clone(), id: 8, failed_only: true }));
        assert!(!buttons.iter().any(|b| matches!(b, Do::Rerun { id: 7, .. })));
        assert!(!c.items.iter().any(|i| matches!(i, SideItem::Section(t) if t.contains("QUIET"))));
    }

    #[test]
    fn wraps_words() {
        assert_eq!(wrap("the quick brown fox jumps", 10), ["the quick", "brown fox", "jumps"]);
        assert_eq!(wrap("abcdefghijklmnop", 8), ["abcdefgh", "ijklmnop"]);
        assert_eq!(wrap("a\n\nb", 10), ["a", "", "b"]);
    }

    #[test]
    fn folder_of_repos() {
        let p = Palette::from_theme(&nterm_config::Theme::default());
        let snap: Result<Snapshot, String> = Err("fatal: not a git repository".into());
        let repos = vec!["go-order".to_string(), "go-risk".to_string()];
        let c = git(&p, &GitInfo { status: None, snap: Some(&snap), ready: true, loading: false, dir: Some("/home/me/src/org"), pinned: false, repos: &repos });
        let picks: Vec<Do> = c.rows.iter().flatten().cloned().collect();
        assert_eq!(picks, [Do::PickRepo("/home/me/src/org/go-order".into()), Do::PickRepo("/home/me/src/org/go-risk".into())]);
        assert_eq!(short("/home/me/src/org"), "~/src/org");
    }

    #[test]
    fn quotes() {
        assert_eq!(quote("src/app.rs"), "src/app.rs");
        assert_eq!(quote("my file.txt"), "\"my file.txt\"");
    }

    #[test]
    fn git_content_has_actions() {
        let p = Palette::from_theme(&nterm_config::Theme::default());
        let snap: Result<Snapshot, String> = Ok(Snapshot {
            branch: "main".into(),
            changes: vec![nterm_git::cli::Change { code: " M".into(), path: "a.rs".into() }],
            branches: vec!["main".into(), "dev".into()],
            ..Default::default()
        });
        let c = git(&p, &GitInfo { status: None, snap: Some(&snap), ready: true, loading: false, dir: None, pinned: false, repos: &[] });
        let actions: Vec<Do> = c.rows.iter().flatten().cloned().collect();
        assert!(actions.contains(&Do::Run("git diff HEAD -- a.rs".into())));
        assert!(actions.contains(&Do::Run("git switch dev".into())));
        // Busy pane: nothing runs.
        let c = git(&p, &GitInfo { status: None, snap: Some(&snap), ready: false, loading: false, dir: None, pinned: false, repos: &[] });
        assert!(!c.rows.iter().flatten().any(|a| matches!(a, Do::Run(_))));
        assert_eq!(c.items.len(), c.rows.len());
        assert_eq!(c.items.len(), c.buttons.len());
    }
}
