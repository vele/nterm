//! The docked side panel: Claude Code sessions and their agents with your plan
//! usage (Ctrl+Shift+A), or the git state of the focused pane's repository with
//! buttons for the usual git commands (Ctrl+Shift+G).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use nterm_claude::{ClaudeSession, Status};
use nterm_git::cli::Snapshot;
use nterm_render::palette::{Palette, mix};
use nterm_render::{CLAUDE_COLOR, Rgba, SideHit, SideItem};

use crate::claude::ago;
use crate::usage::{Usage, resets};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Agents,
    Git,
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
}

pub struct SidePanel {
    pub tab: Tab,
    pub scroll: usize,
    pub hover: Option<SideHit>,
}

/// Rows plus what each row and button does.
#[derive(Default)]
pub struct Content {
    pub items: Vec<SideItem>,
    pub rows: Vec<Option<Do>>,
    pub buttons: Vec<Vec<Option<Do>>>,
}

impl Content {
    fn push(&mut self, item: SideItem, action: Option<Do>) {
        self.items.push(item);
        self.rows.push(action);
        self.buttons.push(Vec::new());
    }

    fn line(&mut self, indent: u8, spans: Vec<(String, Rgba, bool)>, action: Option<Do>) {
        let clickable = action.is_some();
        self.push(SideItem::Line { spans, indent, clickable }, action);
    }

    fn buttons(&mut self, bs: Vec<(&str, Option<Do>)>) {
        self.items.push(SideItem::Buttons(bs.iter().map(|(l, a)| (l.to_string(), a.is_some())).collect()));
        self.rows.push(None);
        self.buttons.push(bs.into_iter().map(|(_, a)| a).collect());
    }

    /// What a click on `hit` does.
    pub fn action(&self, hit: SideHit) -> Option<Do> {
        match hit {
            SideHit::Row(i) => self.rows.get(i).cloned().flatten(),
            SideHit::Button(i, j) => self.buttons.get(i).and_then(|b| b.get(j)).cloned().flatten(),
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
        if title != row.tab {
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

#[cfg(test)]
mod tests {
    use super::*;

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
