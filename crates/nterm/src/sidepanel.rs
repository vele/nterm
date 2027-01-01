//! The docked side panel: Claude Code sessions and their agents with your plan
//! usage (Ctrl+Shift+A), the git state of the focused pane's repository with
//! buttons for the usual git commands (Ctrl+Shift+G), and GitHub Actions runs
//! and deployments for the repositories open in panes, and self-hosted runners.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use nterm_claude::{ClaudeSession, Status, Subagent};
use nterm_claude::answer::Ask;
use nterm_claude::protocol::Question;
use nterm_config::ProfileKind;
use nterm_git::GitHubRepo;
use nterm_git::actions::{RunState, Snapshot as Actions};
use nterm_git::cli::{Change, Snapshot};
use nterm_render::palette::{Palette, mix};
use nterm_render::{CLAUDE_COLOR, Rect, Rgba, SideHit, SideItem, cells, fit_cells, shorten};

use crate::answering::{Answering, Progress};
use crate::claude::{HookPlace, ago};
use crate::usage::{Usage, resets};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Agents,
    Git,
    Ci,
    Runners,
    A32,
    Vault,
}

impl Tab {
    pub const ALL: [Tab; 6] = [Tab::Agents, Tab::Git, Tab::Ci, Tab::Runners, Tab::A32, Tab::Vault];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Agents => "Agents",
            Tab::Git => "Git",
            Tab::Ci => "CI",
            Tab::Runners => "Runners",
            Tab::A32 => "a32",
            Tab::Vault => "Vault",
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
    /// Show what git says with these arguments in this directory, in a split of its own.
    View { dir: String, args: Vec<String> },
    /// Ask for a commit message, then commit with this (`git`, or [`git_in`] a folder).
    Commit(String),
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
    /// Show or hide a runner host's idle and offline runners.
    ToggleHost(String),
    /// Reinstall the Claude Code hooks in these places.
    UpdateHooks(Vec<HookPlace>),
    /// Pick an option of the question dialog `ask` that this pane has open.
    Choose { pane: nterm_term::PaneId, ask: PathBuf, question: usize, option: usize },
    /// Answer that dialog with what's picked.
    Answer { pane: nterm_term::PaneId, ask: PathBuf },
}

impl Do {
    /// Whether it's part of answering a question.
    pub fn answers(&self) -> bool {
        matches!(self, Do::Choose { .. } | Do::Answer { .. })
    }
}

#[derive(Default)]
pub struct SidePanel {
    pub tab: Tab,
    pub scroll: usize,
    pub hover: Option<SideHit>,
    pub shown: Shown,
}

/// How long an answer control must have been in its place before a click counts.
const STEADY: Duration = Duration::from_millis(400);

/// Where the controls that answer a question were lately, each time from when. What
/// other sessions do moves them, so one can slip under a click that was meant for
/// another, and an answer can't be taken back.
#[derive(Default)]
pub struct Shown(Vec<(Instant, Vec<(Rect, Do)>)>);

impl Shown {
    /// These have just been drawn (see [`Content::controls`]).
    pub fn note(&mut self, controls: Vec<(Rect, Do)>, now: Instant) {
        if self.0.last().is_none_or(|(_, last)| *last != controls) {
            self.0.push((now, controls));
        }
        let from = self.steady_from(now).unwrap_or(0);
        self.0.drain(..from);
    }

    /// Whether `control` has been at this point long enough to be what a click means.
    pub fn is_steady(&self, x: f32, y: f32, control: &Do, now: Instant) -> bool {
        let at = |shown: &[(Rect, Do)]| shown.iter().find(|(r, _)| r.contains(x, y)).is_some_and(|(_, c)| c == control);
        self.steady_from(now).is_some_and(|from| self.0[from..].iter().all(|(_, shown)| at(shown)))
    }

    /// What was on screen when that time began.
    fn steady_from(&self, now: Instant) -> Option<usize> {
        self.0.iter().rposition(|(at, _)| now.duration_since(*at) >= STEADY)
    }
}

/// Rows plus what each row and button does.
#[derive(Default)]
pub struct Content {
    pub items: Vec<SideItem>,
    pub rows: Vec<Option<Do>>,
    pub buttons: Vec<Vec<Option<Do>>>,
    /// The Send buttons, also those with nothing to send yet.
    sends: Vec<(SideHit, Do)>,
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

    /// The controls that answer a question, where they are laid out.
    pub fn controls(&self, hits: Vec<(Rect, SideHit)>) -> Vec<(Rect, Do)> {
        let send = |hit| self.sends.iter().find(|(h, _)| *h == hit).map(|(_, send)| send.clone());
        hits.into_iter().filter_map(|(r, hit)| Some((r, send(hit).or_else(|| self.action(hit).filter(Do::answers))?))).collect()
    }
}

/// One Claude session to list: its pane, the tab's title, the session.
pub struct AgentRow<'a> {
    pub pane: nterm_term::PaneId,
    /// The number of its tab, and its own in that tab when it's split.
    pub place: (usize, Option<usize>),
    pub tab: String,
    pub session: &'a ClaudeSession,
    /// It finished a turn you haven't seen.
    pub unread: bool,
    /// The repository Claude works in.
    pub repo: Option<nterm_git::RepoStatus>,
    /// Its open question, if it can be answered here.
    pub answering: Option<&'a Answering>,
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

/// `outdated`: where a session's hooks are older than this nterm's. `cols`: how
/// many cells a line has.
pub fn agents(p: &Palette, usage: &Usage, sessions: &[AgentRow], outdated: &[HookPlace], cols: usize, now: SystemTime) -> Content {
    let fg = p.foreground;
    let muted = mix(p.chrome, fg, 0.5);
    let warn = p.colors[3];
    let mut c = Content::default();

    if !outdated.is_empty() {
        let names: Vec<&str> = outdated
            .iter()
            .map(|p| match p {
                HookPlace::Local => if cfg!(windows) { "Windows" } else { "this computer" },
                HookPlace::Wsl(distro) => distro,
                HookPlace::Elsewhere => "another machine",
            })
            .collect();
        c.line(0, vec![s("Claude hooks are out of date", warn), s(format!("  {}", names.join(", ")), muted)], None);
        let reachable: Vec<HookPlace> = outdated.iter().filter(|p| **p != HookPlace::Elsewhere).cloned().collect();
        if !reachable.is_empty() {
            c.buttons(vec![("Update", Some(Do::UpdateHooks(reachable)))]);
        }
        c.push(SideItem::Gap, None);
    }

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
        // Not what the request said, but good enough not to complain about it.
        _ if usage.seen_at.is_some() => {
            let at = usage.seen_at.max(usage.fetched_at.filter(|_| usage.error.is_none())).unwrap_or(now);
            c.line(0, vec![s(format!("from Claude's status line · {} ago", since(now, at)), muted)], Some(Do::Refresh));
        }
        (Some(e), _) => c.line(0, vec![s(e.clone(), warn)], Some(Do::Refresh)),
        (None, None) => c.line(0, vec![s("Fetching usage…", muted)], None),
        (None, Some(at)) if usage.limits.is_empty() => c.line(0, vec![s(format!("No limits in play · checked {} ago", since(now, at)), muted)], Some(Do::Refresh)),
        (None, Some(at)) => c.line(0, vec![s(format!("checked {} ago · click to refresh", since(now, at)), muted)], Some(Do::Refresh)),
    }

    c.push(SideItem::Gap, None);
    c.push(SideItem::Section(format!("SESSIONS ({}){}", sessions.len(), total_cost(sessions))), None);
    if sessions.is_empty() {
        c.line(0, vec![s("No Claude Code sessions.", muted)], None);
        c.line(0, vec![s("Run claude in a tab and it shows up here.", muted)], None);
    }
    let shared = shared_checkouts(sessions);
    for (row, shared) in sessions.iter().zip(shared) {
        let x = row.session;
        let go = || Some(Do::FocusPane(row.pane));
        let (glyph, color) = match x.status {
            _ if x.no_news.is_some() => ("○", muted),
            Status::Working => ("✳", CLAUDE_COLOR),
            Status::Background => ("✳", mix(p.chrome, CLAUDE_COLOR, BACKGROUND_DIM)),
            Status::WaitingForInput => ("●", warn),
            // As on the tab.
            _ if row.unread && x.error_text().is_some() => ("✕", p.colors[1]),
            _ if row.unread => ("✓", p.colors[2]),
            Status::Idle => ("○", muted),
            Status::Ended => ("✕", muted),
        };
        let title = x.title.clone().unwrap_or_else(|| row.tab.clone());
        let mut head = vec![b(format!("{glyph} "), color), b(title.clone(), fg)];
        if !same_title(&title, &row.tab) {
            head.push(s(format!("  {}", row.tab), muted));
        }
        c.line(0, head, go());
        if let Some(repo) = row.repo.as_ref().filter(|r| !only_repeats(r, &[&title, &row.tab])) {
            c.line(2, repo_line(repo, p, cols.saturating_sub(2)), repo.pr.as_ref().map(|pr| Do::OpenUrl(pr.url.clone())).or_else(go));
        }
        if let Some((other, place)) = shared {
            c.line(2, vec![s(format!("same checkout as {place}"), muted)], Some(Do::FocusPane(other)));
        }
        // An idle session stays short: what Claude answered says what it's about.
        let result = x.last_result.as_ref().filter(|_| x.status == Status::Idle && x.no_news.is_none() && x.error_text().is_none());
        if result.is_none() || x.busy_share(now, STRIP_SPAN) > 0.0 {
            c.line(2, activity_strip(p, x, now), go());
        }

        // What it's doing (or what it needs).
        let doing = match x.status {
            Status::WaitingForInput => x.attention.clone().unwrap_or_else(|| "needs your input".into()),
            _ => {
                let a = x.activity();
                if a.is_empty() { x.status.label().to_string() } else { a }
            }
        };
        let doing_color = if x.status == Status::WaitingForInput { warn } else { fg };
        let mut line = vec![s(doing, doing_color)];
        if x.no_news.is_none() {
            line.push(s(format!(" · {}", since(now, x.status_since)), muted));
        }
        let mut facts = Vec::new();
        if let Some(result) = result {
            c.line(2, vec![s(result.clone(), muted)], go());
            facts.extend([x.activity(), coarse(now.duration_since(x.status_since).unwrap_or_default())]);
        } else {
            c.line(2, line, go());
        }
        if let Some((a, ask)) = row.answering.and_then(|a| Some((a, a.ask()?))) {
            answer_rows(&mut c, p, a, ask, row.pane, cols);
        } else {
            for (text, color) in question_lines(&x.questions, cols.saturating_sub(2)) {
                c.line(2, vec![s(text, if color { fg } else { muted })], go());
            }
        }

        // Cents that add up to the total say nothing more.
        let since_prompt = x.cost_since_prompt().filter(|c| *c >= 0.005 && x.total_cost_usd.is_some_and(|total| total - c >= 0.005));
        if let Some(m) = x.model_and_effort() {
            facts.push(m);
        }
        if let Some(cost) = x.total_cost_usd {
            facts.push(match since_prompt.filter(|_| result.is_some()) {
                Some(since) => format!("${cost:.2} (+${since:.2})"),
                None => format!("${cost:.2}"),
            });
        }
        if let Some(pct) = x.context_percent {
            facts.push(format!("{pct:.0}% ctx"));
        }
        if let Some(mode) = x.permission_mode.as_deref().filter(|m| *m != "default") {
            facts.push(mode.to_string());
        }
        if x.status == Status::Idle && x.cache_cold(now) {
            facts.push("cache cold".into());
        }
        if result.is_none() {
            facts.push(format!("up {}", since(now, x.started_at)));
        }
        c.line(2, vec![s(facts.join(" · "), muted)], None);
        if let Some(prompt) = x.last_prompt.as_ref().filter(|_| result.is_none() && x.questions.is_empty()) {
            let cost = since_prompt.map(|c| format!("+${c:.2} since ")).unwrap_or_default();
            c.line(2, vec![s(format!("{cost}“{prompt}”"), muted)], None);
        }
        if let Some(err) = &x.error_text() {
            c.line(2, vec![s(format!("✕ {err}"), p.colors[1])], None);
        }
        // The question itself is a running tool, too.
        for t in x.running_tools.iter().filter(|t| x.questions.is_empty() || Some(&t.description) != x.attention.as_ref()) {
            c.line(2, vec![s("▸ ", CLAUDE_COLOR), s(t.description.clone(), fg), s(format!(" · {}", since(now, t.started_at)), muted)], None);
        }
        if let Some(w) = x.workflow() {
            c.line(2, vec![s("○ ", CLAUDE_COLOR), s(w.label(), fg)], None);
        }
        // Agents, running first, like Claude Code's own list.
        let subs = agent_tree(&x.subagents);
        let shown = subs.iter().filter(|(_, a)| !a.finished).count().max(3).min(subs.len());
        for (depth, a) in subs.iter().take(shown) {
            let indent = 2 + 2 * depth;
            let kind = a.subagent_type.clone().unwrap_or_else(|| "agent".into());
            let desc = a.description.clone().unwrap_or_default();
            let bg = if a.background { " (background)" } else { "" };
            if a.finished {
                let took = a.finished_at.and_then(|f| f.duration_since(a.started_at).ok()).unwrap_or_default();
                c.line(indent, vec![s("✓ ", p.colors[2]), s(format!("{kind}{bg}  "), muted), s(desc, muted), s(format!(" · done in {}", ago(took)), muted)], None);
            } else {
                let other = x.agent_difference(a).map(|d| format!(" · {d}")).unwrap_or_default();
                let desc = if desc.is_empty() { desc } else { format!("  {desc}") };
                c.line(indent, vec![s("○ ", CLAUDE_COLOR), b(format!("{kind}{bg}"), fg), s(other, muted), s(desc, fg), s(format!(" · {}", since(now, a.started_at)), muted)], None);
                if let Some(act) = &a.activity {
                    c.line(indent + 2, vec![s(format!("└ {act}"), muted)], None);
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

/// What the sessions have cost together, for their header. Claude Code computes
/// each at the API's list prices, which isn't what a plan bills: say so.
fn total_cost(sessions: &[AgentRow]) -> String {
    let costs: Vec<f64> = sessions.iter().filter_map(|r| r.session.total_cost_usd).collect();
    let total: f64 = costs.iter().sum();
    if sessions.len() < 2 || total < 0.005 {
        return String::new();
    }
    format!(" · ≈ ${total:.2} at list prices")
}

/// How long, without the seconds that only matter in the first minute.
fn coarse(d: Duration) -> String {
    match d.as_secs() / 60 {
        0 => ago(d),
        m @ 1..60 => format!("{m}m"),
        m => format!("{}h{:02}m", m / 60, m % 60),
    }
}

/// How many lines a question gets, and how many of its options show.
const QUESTION_LINES: usize = 3;
const OPTIONS_SHOWN: usize = 5;

/// The first of the questions Claude asks, over a few lines `width` cells wide,
/// and its options, numbered as Claude Code numbers them. The bool says whether
/// a line is part of the question; the rest is muted.
fn question_lines(questions: &[Question], width: usize) -> Vec<(String, bool)> {
    let Some(q) = questions.first() else { return Vec::new() };
    let mut out: Vec<(String, bool)> = wrap(q.question.as_deref().unwrap_or_default(), width, QUESTION_LINES).into_iter().map(|l| (l, true)).collect();
    out.extend(q.options.iter().take(OPTIONS_SHOWN).enumerate().map(|(i, o)| (format!("{}. {}", i + 1, o.label.split_whitespace().collect::<Vec<_>>().join(" ")), true)));
    let mut more = Vec::new();
    if q.options.len() > OPTIONS_SHOWN {
        more.push(format!("+{} options", q.options.len() - OPTIONS_SHOWN));
    }
    if questions.len() > 1 {
        more.push(format!("+{} question{}", questions.len() - 1, if questions.len() == 2 { "" } else { "s" }));
    }
    if q.multi_select {
        more.push("pick any number".into());
    }
    if !more.is_empty() {
        out.push((more.join(" · "), false));
    }
    out
}

/// A line of a question that can be answered here.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AskLine {
    /// Which of several questions, and that it takes several options.
    Note(String),
    Question(String),
    /// Of an option (question, option): its label, first the line with the mark.
    Label(usize, usize, bool, String),
    Description(usize, usize, String),
}

/// All the questions of a dialog with all their options, nothing cut, in lines for
/// `width` cells. What's picked isn't in it: lines that moved with a click could put
/// something else under the next one.
fn ask_lines(ask: &Ask, width: usize) -> Vec<AskLine> {
    let all = |text: &str, indent: usize| wrap(&text.replace(|c: char| c.is_control() && !c.is_whitespace(), "?"), width.saturating_sub(indent), usize::MAX);
    let mut out = Vec::new();
    for (i, q) in ask.questions.iter().enumerate() {
        if ask.questions.len() > 1 {
            out.push(AskLine::Note(format!("{} of {}", i + 1, ask.questions.len())));
        }
        out.extend(all(&q.question, 0).into_iter().map(AskLine::Question));
        if q.multi_select {
            out.push(AskLine::Note("pick any number".into()));
        }
        for (j, o) in q.options.iter().enumerate() {
            out.extend(all(&o.label, 2).into_iter().enumerate().map(|(k, l)| AskLine::Label(i, j, k == 0, l)));
            out.extend(all(o.description.as_deref().unwrap_or_default(), 2).into_iter().map(|l| AskLine::Description(i, j, l)));
        }
    }
    out
}

/// Whether a question can be shown in full, with its buttons, in a panel of `rows`
/// lines of `cols` cells. Otherwise it's for the pane.
pub fn ask_fits(ask: &Ask, cols: usize, rows: usize) -> bool {
    // With the gap around them.
    const BUTTONS: usize = 3;
    ask_lines(ask, cols.saturating_sub(2)).len() + BUTTONS <= rows
}

/// A question with its options to pick from, and Send. A click anywhere else in it
/// goes to the pane, as does every click once the answer is on its way.
fn answer_rows(c: &mut Content, p: &Palette, a: &Answering, ask: &Ask, pane: nterm_term::PaneId, cols: usize) {
    let fg = p.foreground;
    let muted = mix(p.chrome, fg, 0.5);
    let go = Some(Do::FocusPane(pane));
    let choosing = a.progress() == Progress::Choosing;
    let pick = |question: usize, option: usize| {
        if choosing { Some(Do::Choose { pane, ask: ask.id().into(), question, option }) } else { go.clone() }
    };
    for line in ask_lines(ask, cols.saturating_sub(2)) {
        match line {
            AskLine::Note(t) => c.line(2, vec![s(t, muted)], go.clone()),
            AskLine::Question(t) => c.line(2, vec![s(t, fg)], go.clone()),
            AskLine::Label(q, o, first, t) => {
                let on = a.is_chosen(q, o);
                let mark = match (first, ask.questions[q].multi_select, on) {
                    (false, ..) => "  ",
                    (_, false, false) => "○ ",
                    (_, false, true) => "● ",
                    (_, true, false) => "☐ ",
                    (_, true, true) => "☑ ",
                };
                let color = if on { p.accent } else { fg };
                c.line(2, vec![s(mark, if on { p.accent } else { muted }), (t, color, on)], pick(q, o));
            }
            AskLine::Description(q, o, t) => c.line(4, vec![s(t, muted)], pick(q, o)),
        }
    }
    if a.progress() != Progress::NotTaken {
        c.push(SideItem::Gap, None);
    }
    let answer = Do::Answer { pane, ask: ask.id().into() };
    if choosing {
        c.sends.push((SideHit::Button(c.items.len(), 0), answer.clone()));
    }
    let send = match a.progress() {
        Progress::Choosing => ("Send", a.ready().then_some(answer)),
        Progress::Sent => ("Sent", None),
        Progress::NotTaken => {
            c.line(2, vec![s("Claude didn't take that: answer it in the pane", p.colors[3])], go.clone());
            c.push(SideItem::Gap, None);
            c.buttons(vec![("Go to the pane", go)]);
            return;
        }
    };
    c.buttons(vec![send, ("Other: in the pane", go)]);
}

/// A session's repository: its name, the branch, the pull request and its checks in
/// `width` cells. The last two get their room first: a click opens the pull request,
/// and a failing check mustn't be what is cut.
fn repo_line(repo: &nterm_git::RepoStatus, p: &Palette, width: usize) -> Vec<(String, Rgba, bool)> {
    let news: Vec<_> = crate::app::git_badges(repo, p).into_iter().skip(1).map(|(text, color)| s(format!("  {text}"), color)).collect();
    // The branch sign is wider than its cell.
    let sign = "⎇  ";
    let room = width.saturating_sub(cells(sign) + news.iter().map(|(t, ..)| cells(t)).sum::<usize>());
    let branch = format!("{} {}", repo_name(repo), repo.head.label());
    let mut line = vec![s(format!("{sign}{}", shorten(&branch, room.max(1))), mix(p.chrome, p.foreground, 0.5))];
    line.extend(news);
    line
}

/// The repository's name. In a worktree that Claude Code made, in
/// `<repository>/.claude/worktrees/<name>`, the folder only says what the branch does.
fn repo_name(repo: &nterm_git::RepoStatus) -> String {
    let mut up = repo.root.iter().rev().skip(1);
    match (up.next(), up.next(), up.next()) {
        (Some(w), Some(c), Some(name)) if w == "worktrees" && c == ".claude" => name.to_string_lossy().into_owned(),
        _ => repo.name.clone(),
    }
}

/// `text` over at most `max` lines of `width` cells, broken between words
/// where possible; "…" ends the last line if there's more.
fn wrap(text: &str, width: usize, max: usize) -> Vec<String> {
    let width = width.max(2);
    let mut lines: Vec<String> = Vec::new();
    for mut word in text.split_whitespace() {
        if let Some(line) = lines.last_mut().filter(|l| cells(l) + 1 + cells(word) <= width) {
            line.push(' ');
            line.push_str(word);
            continue;
        }
        while !word.is_empty() {
            let (line, rest) = word.split_at(fit_cells(word, width).len());
            lines.push(line.to_string());
            word = rest;
        }
    }
    if lines.len() > max {
        lines.truncate(max);
        if let Some(last) = lines.last_mut() {
            *last = format!("{}…", fit_cells(last, width - 1));
        }
    }
    lines
}

/// Whether a session's repository line would only repeat its `titles`: they name
/// the repository and the branch (its main one goes without saying), and there's
/// no pull request or CI to show.
fn only_repeats(repo: &nterm_git::RepoStatus, titles: &[&str]) -> bool {
    // As a word of its own: "main" isn't in "maintenance".
    let named = |name: &str| {
        titles.iter().any(|t| {
            let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
            t.match_indices(name).any(|(i, _)| edge(t[..i].chars().next_back()) && edge(t[i + name.len()..].chars().next()))
        })
    };
    let quiet = repo.pr.is_none() && repo.checks.is_none_or(|c| c.state == nterm_git::CheckState::None);
    quiet && named(&repo_name(repo)) && (matches!(repo.head.label(), "main" | "master") || named(repo.head.label()))
}

/// For each session, another live one in the same checkout, where the two can
/// overwrite each other's work: its pane, and where that is. Worktrees of one
/// repository have a checkout each.
fn shared_checkouts(sessions: &[AgentRow]) -> Vec<Option<(nterm_term::PaneId, String)>> {
    let root = |r: &AgentRow| r.repo.as_ref().filter(|_| r.session.status != Status::Ended).map(|repo| repo.root.clone());
    let roots: Vec<_> = sessions.iter().map(root).collect();
    let n = sessions.len();
    (0..n)
        .map(|i| {
            roots[i].as_ref()?;
            // The next in line, so that following the lines visits them all.
            let others: Vec<usize> = (1..n).map(|k| (i + k) % n).filter(|j| roots[*j] == roots[i]).collect();
            let other = &sessions[*others.first()?];
            let mut place = match other.place {
                (tab, Some(pane)) if tab == sessions[i].place.0 => format!("pane {pane}"),
                (tab, Some(pane)) => format!("tab {tab}, pane {pane}"),
                (tab, None) => format!("tab {tab}"),
            };
            if others.len() > 1 {
                place.push_str(&format!(" and {} more", others.len() - 1));
            }
            Some((other.pane, place))
        })
        .collect()
}

/// Running agents first, the newest on top, each followed by the running agents
/// it started itself (with how deep those are). Then the finished ones.
fn agent_tree(agents: &[Subagent]) -> Vec<(u8, &Subagent)> {
    fn add<'a>(out: &mut Vec<(u8, &'a Subagent)>, running: &[&'a Subagent], a: &'a Subagent, depth: u8) {
        out.push((depth, a));
        for child in running.iter().filter(|c| a.agent_id.is_some() && c.parent == a.agent_id) {
            // Deeper ones stay in reach, and a loop can't happen.
            if !out.iter().any(|(_, o)| std::ptr::eq(*o, *child)) {
                add(out, running, child, (depth + 1).min(3));
            }
        }
    }
    let mut sorted: Vec<&Subagent> = agents.iter().collect();
    sorted.sort_by_key(|a| (a.finished, std::cmp::Reverse(a.started_at)));
    let (finished, running): (Vec<&Subagent>, Vec<&Subagent>) = sorted.into_iter().partition(|a| a.finished);
    let mut out = Vec::new();
    for a in &running {
        let nested = a.parent.is_some() && running.iter().any(|p| p.agent_id == a.parent);
        if !nested {
            add(&mut out, &running, a, 0);
        }
    }
    out.extend(finished.into_iter().map(|a| (0, a)));
    out
}

/// How much of Claude's orange is left while only background work runs.
const BACKGROUND_DIM: f32 = 0.6;

/// How far back the activity strip reaches, and in how many cells.
const STRIP_SPAN: Duration = Duration::from_secs(3600);
const STRIP_CELLS: usize = 30;

/// The last hour of a session, two minutes a cell: tall orange while working,
/// tall yellow while it needed you, lower and dimmer while only background work
/// ran, a low line while idle. Then how busy it was.
fn activity_strip(p: &Palette, x: &ClaudeSession, now: SystemTime) -> Vec<(String, Rgba, bool)> {
    let faint = mix(p.chrome, p.foreground, 0.3);
    let muted = mix(p.chrome, p.foreground, 0.5);
    let mut spans: Vec<(String, Rgba, bool)> = Vec::new();
    for slot in x.activity_slots(now, STRIP_SPAN, STRIP_CELLS) {
        let (glyph, color) = match slot {
            Some(Status::Working) => ('▆', CLAUDE_COLOR),
            Some(Status::Background) => ('▃', mix(p.chrome, CLAUDE_COLOR, BACKGROUND_DIM)),
            Some(Status::WaitingForInput) => ('▆', p.colors[3]),
            Some(Status::Idle | Status::Ended) => ('▁', faint),
            None => (' ', faint),
        };
        match spans.last_mut() {
            Some((text, c, _)) if *c == color => text.push(glyph),
            _ => spans.push((glyph.to_string(), color, false)),
        }
    }
    let busy = x.busy_share(now, STRIP_SPAN);
    spans.push(s(format!(" {:.0}% busy · 1h", busy * 100.0), muted));
    spans
}

/// The git panel for one repository.
pub struct GitInfo<'a> {
    pub status: Option<&'a nterm_git::RepoStatus>,
    pub snap: Option<&'a Result<Snapshot, String>>,
    /// The focused pane is at a shell prompt, so commands can run there.
    pub ready: bool,
    /// Its shell says so itself (shell integration): without that it's a guess.
    pub marked: bool,
    /// It's a split that only shows git's output.
    pub viewer: bool,
    /// The shell that reads what is typed there.
    pub shell: ProfileKind,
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
    // Only where a prompt is sure to be: Claude Code may run in the pane, or an editor.
    let types = g.ready && g.marked;
    let git = g.dir.filter(|_| g.pinned).map_or("git".to_string(), |dir| git_in(g.shell, dir));
    let run = |args: &str| types.then(|| Do::Run(format!("{git} {args}")));
    // What changes nothing can also run in a split of its own.
    let look = |args: &str| match g.dir {
        Some(dir) if !g.marked => Some(Do::View { dir: dir.into(), args: args.split(' ').map(str::to_string).collect() }),
        _ => run(args),
    };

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
    if let Some(why) = buttons_off(g) {
        c.line(0, vec![s(why, p.colors[3])], None);
    }
    let dirty = !snap.changes.is_empty();
    let repo_url = g.status.and_then(|r| r.remote.as_ref()).map(|r| format!("https://github.com/{}/{}", r.owner, r.repo));
    c.push(SideItem::Gap, None);
    c.buttons(vec![
        ("Fetch", run("fetch --prune")),
        ("Pull", run("pull --ff-only")),
        ("Push", run("push")),
        ("Status", look("status")),
        ("Diff", look("diff")),
        ("Log", look("log --oneline --graph --decorate -n 30")),
        ("Commit…", (types && dirty).then(|| Do::Commit(git.clone()))),
        ("Stash", run("stash push -u").filter(|_| dirty)),
        ("Pop", run("stash pop").filter(|_| snap.stashes > 0)),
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
        c.line(0, vec![s(format!("{} ", ch.code.replace(' ', "·")), color), s(ch.path.replace(char::is_control, "?"), fg)], show_change(g, snap, ch));
    }
    if snap.changes.len() > 40 {
        c.line(0, vec![s(format!("+{} more", snap.changes.len() - 40), muted)], None);
    }

    c.push(SideItem::Gap, None);
    c.push(SideItem::Section("BRANCHES".into()), None);
    for br in &snap.branches {
        let current = *br == snap.branch;
        let spans = if current { vec![s("● ", p.accent), b(br.clone(), fg)] } else { vec![s("  ", muted), s(br.clone(), fg)] };
        c.line(0, spans, (!current).then(|| run(&format!("switch {}", quote(br)))).flatten());
    }

    c.push(SideItem::Gap, None);
    c.push(SideItem::Section("RECENT COMMITS".into()), None);
    for (sha, subject, when) in &snap.commits {
        c.line(0, vec![s(format!("{sha} "), p.colors[3]), s(subject.clone(), fg), s(format!(" · {when}"), muted)], look(&format!("show --stat {sha}")));
    }
    if snap.stashes > 0 {
        c.line(0, vec![s(format!("{} stash entr{}", snap.stashes, if snap.stashes == 1 { "y" } else { "ies" }), muted)], None);
    }
    c
}

/// Why buttons are off, if they are.
fn buttons_off(g: &GitInfo) -> Option<&'static str> {
    if g.viewer {
        Some("This split only shows git: use the shell's pane.")
    } else if !g.marked {
        Some("No shell integration here: you can only look.")
    } else if !g.ready {
        Some("Pane busy: buttons are off, files open in a split.")
    } else {
        None
    }
}

/// `git` for a repository that the shell isn't in, to type there. The shell itself stays
/// where it is.
fn git_in(shell: ProfileKind, dir: &str) -> String {
    // In WSL or a remote shell started from PowerShell, say.
    let shell = if dir.starts_with('/') { ProfileKind::Wsl } else { shell };
    let backslash = matches!(shell, ProfileKind::PowerShell | ProfileKind::Cmd);
    let plain = dir.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:".contains(c) || (backslash && c == '\\'));
    let dir = if plain { dir.to_string() } else { crate::input::shell_quote(shell, dir) };
    format!("git -C {dir}")
}

/// The ways to commit with `git` (see [`Do::Commit`]): what each does, and its command.
pub fn commits(git: &str, message: &str) -> [(String, String); 3] {
    let m = quote(message);
    let m = if m.starts_with('"') { m } else { format!("\"{m}\"") };
    [
        (format!("Commit all changes: \u{201c}{message}\u{201d}"), format!("{git} commit -am {m}")),
        ("Commit staged changes only".into(), format!("{git} commit -m {m}")),
        ("Stage everything (new files too) and commit".into(), format!("{git} add -A && {git} commit -m {m}")),
    ]
}

/// What a split that shows `git <args>` is called: the file, or the command.
pub fn view_title(args: &[String]) -> String {
    match args {
        [.., path] if args.iter().any(|a| a == "--") => path.clone(),
        [command, ..] => format!("git {command}"),
        [] => "git".into(),
    }
}

/// What a click on a changed file does: its diff, typed at the prompt if there surely
/// is one there and the name means the same to every shell. Otherwise git runs in a
/// split of its own, so nothing is typed at a program such as Claude Code.
fn show_change(g: &GitInfo, snap: &Snapshot, ch: &Change) -> Option<Do> {
    // Before the first commit there's no HEAD to compare with.
    let base = if snap.unborn { "--cached" } else { "HEAD" };
    let plain = !ch.path.starts_with('-') && ch.path.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c));
    // The paths count from the root of the repository, which a shell may not be in.
    let at_root = match (&snap.root, g.dir) {
        (Some(root), Some(dir)) => !g.pinned && same_dir(root, dir),
        _ => !g.pinned,
    };
    if g.ready && g.marked && plain && at_root && ch.code != "??" {
        return Some(Do::Run(format!("git diff {base} -- {}", ch.path)));
    }
    let args: &[&str] = match ch.code.as_str() {
        // A new folder: what's in it.
        "??" if ch.path.ends_with('/') => &["--literal-pathspecs", "-p", "ls-files", "--others", "--exclude-standard", "--"],
        // git doesn't know the file, so it has no diff: all of it is new.
        "??" => &["diff", "--no-index", "--", "/dev/null"],
        _ => &["--literal-pathspecs", "diff", base, "--"],
    };
    // Alone, a "-" would mean the standard input.
    let path = if ch.path.starts_with('-') { format!("./{}", ch.path) } else { ch.path.clone() };
    Some(Do::View {
        dir: snap.root.clone().or_else(|| g.dir.map(str::to_string))?,
        args: args.iter().map(|a| a.to_string()).chain([path]).collect(),
    })
}

/// Whether two spellings (`C:/src`, `c:\src\`) are the same directory.
fn same_dir(a: &str, b: &str) -> bool {
    let norm = |d: &str| {
        let d = d.replace('\\', "/");
        let d = d.trim_end_matches('/');
        // Windows doesn't mind the case.
        if d.as_bytes().get(1) == Some(&b':') { d.to_lowercase() } else { d.to_string() }
    };
    norm(a) == norm(b)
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
        if let Some((free, total)) = i.disk.filter(|(_, t)| *t > 0.0) {
            let v = (1.0 - free / total).clamp(0.0, 1.0) as f32;
            let gb = |b: f64| b / 1_073_741_824.0;
            // Under 10 GB the tenths count.
            let free = if gb(free) < 10.0 { format!("{:.1}", gb(free)) } else { format!("{:.0}", gb(free)) };
            c.push(SideItem::Bar { label: "Disk".into(), value: v, text: format!("{free} GB free of {:.0}", gb(total)), color: load_color(p, v) }, None);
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

/// Self-hosted runners by host: how many are busy, each busy one and for how long,
/// and the busy time today. `open` hosts list their idle and offline runners too.
pub fn runners(p: &Palette, x: &nterm_git::runners::Snapshot, open: &std::collections::HashSet<String>, now: SystemTime) -> Content {
    let fg = p.foreground;
    let muted = mix(p.chrome, fg, 0.5);
    let faint = mix(p.chrome, fg, 0.3);
    let (green, red, yellow) = (p.colors[2], p.colors[1], p.colors[3]);
    let mut c = Content::default();
    c.push(SideItem::Section("RUNNERS".into()), None);
    let all: Vec<_> = x.hosts.iter().flat_map(|h| &h.runners).collect();
    if all.is_empty() {
        let msg = match (&x.error, x.checked) {
            (Some(e), _) => e.clone(),
            (None, None) => "Listing your organizations' runners…".into(),
            (None, Some(_)) => "No self-hosted runners in organizations you administer.".into(),
        };
        c.line(0, vec![s(msg, muted)], Some(Do::Refresh));
    } else {
        let busy = all.iter().filter(|r| r.busy).count();
        let offline = all.iter().filter(|r| !r.online).count();
        let today: Duration = x.hosts.iter().map(|h| h.busy_today()).sum();
        let mut head = vec![b(format!("{busy}"), yellow), s(format!(" of {} busy", all.len()), fg)];
        if offline > 0 {
            head.push(s(format!(" · {offline} offline"), red));
        }
        head.push(s(format!(" · {} today", minutes(today)), muted));
        c.line(0, head, None);
        let mut spark = sparkline(p, &x.series, all.len());
        spark.push(s(format!(" 6h · peak {}", x.series.iter().flatten().max().copied().unwrap_or(0)), muted));
        c.line(0, spark, None);
        if let Some(since) = x.counting_since {
            c.line(0, vec![s(format!("busy time counted by nterm since {}", local_hm(since)), faint)], None);
        }
    }
    for h in &x.hosts {
        c.push(SideItem::Gap, None);
        let is_open = open.contains(&h.name);
        let n = h.runners.len();
        let filled = if n == 0 { 0 } else { (h.busy() * 8).div_ceil(n).min(8) };
        let mut head = vec![
            s(if is_open { "▾ " } else { "▸ " }, muted),
            b(h.name.clone(), fg),
            s("  ", fg),
            s("■".repeat(filled), if h.busy() > 0 { yellow } else { green }),
            s("□".repeat(8 - filled), faint),
            s(format!("  {}/{n}", h.busy()), fg),
            s(format!(" · {}", minutes(h.busy_today())), muted),
        ];
        if h.offline() > 0 {
            head.push(s(format!(" · {} off", h.offline()), red));
        }
        c.line(0, head, Some(Do::ToggleHost(h.name.clone())));
        if h.series.iter().any(Option::is_some) {
            c.line(2, sparkline(p, &h.series, n), Some(Do::ToggleHost(h.name.clone())));
        }
        for r in h.runners.iter().filter(|r| r.busy || is_open) {
            let mut spans = if !r.online {
                vec![s("✕ ", red), s(r.name.clone(), muted), s("  offline", red)]
            } else if r.busy {
                let for_how_long = r.busy_since.map_or_else(|| "busy".to_string(), |t| format!("busy {}", minutes(now.duration_since(t).unwrap_or_default())));
                vec![s("● ", yellow), s(r.name.clone(), fg), s(format!("  {for_how_long}"), yellow)]
            } else {
                vec![s("○ ", green), s(r.name.clone(), fg), s("  idle", muted)]
            };
            if r.online && r.busy_today > Duration::ZERO {
                spans.push(s(format!(" · {} today", minutes(r.busy_today)), muted));
            }
            spans.push(s(format!("  {}", r.org), faint));
            c.line(2, spans, Some(Do::OpenUrl(r.url())));
        }
        let hidden = h.runners.iter().filter(|r| !r.busy).count();
        if !is_open && hidden > 0 && h.busy() > 0 {
            c.line(2, vec![s(format!("+{hidden} idle or offline"), faint)], Some(Do::ToggleHost(h.name.clone())));
        }
    }
    c.push(SideItem::Gap, None);
    if !x.no_access.is_empty() {
        c.line(0, vec![s(format!("No runner access in {} (needs org admin and the admin:org scope).", x.no_access.join(", ")), faint)], None);
    }
    if let (Some(e), false) = (&x.error, all.is_empty()) {
        c.line(0, vec![s(e.clone(), red)], None);
    }
    let checked = match (x.loading, x.checked) {
        (true, _) => "checking…".to_string(),
        (false, Some(t)) => format!("checked {} ago · click to refresh", since(now, t)),
        (false, None) => "click to refresh".to_string(),
    };
    c.line(0, vec![s(checked, muted)], Some(Do::Refresh));
    c
}

/// Busy runners over time as bars, tallest at the window's peak; the color warms
/// as the host fills up (out of `cap` runners). A low line when none were busy,
/// a gap where nterm wasn't watching.
fn sparkline(p: &Palette, series: &[Option<u16>], cap: usize) -> Vec<(String, Rgba, bool)> {
    let faint = mix(p.chrome, p.foreground, 0.3);
    let peak = series.iter().flatten().copied().max().unwrap_or(0).max(1) as f32;
    let cap = (cap as f32).max(peak);
    let mut spans: Vec<(String, Rgba, bool)> = Vec::new();
    for v in series {
        let (glyph, color) = match *v {
            None => (' ', faint),
            Some(0) => ('▁', faint),
            Some(v) => {
                let share = v as f32 / cap;
                let level = (v as f32 / peak * 7.0).ceil().clamp(1.0, 7.0) as u32 + 1;
                (char::from_u32(0x2580 + level).unwrap_or('█'), load_color(p, share))
            }
        };
        match spans.last_mut() {
            Some((text, c, _)) if *c == color => text.push(glyph),
            _ => spans.push((glyph.to_string(), color, false)),
        }
    }
    spans
}

/// "3h05m", "42m" or "0m".
fn minutes(d: Duration) -> String {
    let m = d.as_secs() / 60;
    if m >= 60 { format!("{}h{:02}m", m / 60, m % 60) } else { format!("{m}m") }
}

fn local_hm(t: SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(t).format("%H:%M").to_string()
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

    /// The Agents tab as text, one string a row, and its content.
    fn agents_text(usage: &Usage, sessions: &[&ClaudeSession], outdated: &[HookPlace], now: SystemTime) -> (Vec<String>, Content) {
        let palette = Palette::from_theme(&nterm_config::ThemeConfig::default().resolve());
        let rows: Vec<AgentRow> = sessions.iter().map(|x| row(x)).collect();
        let c = agents(&palette, usage, &rows, outdated, 52, now);
        (text(&c), c)
    }

    /// A session in the only pane of tab 1.
    fn row(session: &ClaudeSession) -> AgentRow<'_> {
        AgentRow { pane: 1, place: (1, None), tab: "tab".into(), session, unread: false, repo: None, answering: None }
    }

    /// The rows as text; sections and the like are empty.
    fn text(c: &Content) -> Vec<String> {
        c
            .items
            .iter()
            .map(|i| match i {
                SideItem::Line { spans, indent, .. } => " ".repeat(*indent as usize) + &spans.iter().map(|(t, _, _)| t.as_str()).collect::<String>(),
                SideItem::Buttons(b) => b.iter().map(|(l, _)| format!("[{l}]")).collect(),
                _ => String::new(),
            })
            .collect()
    }

    fn session(events: &[&str], now: SystemTime) -> ClaudeSession {
        let mut x = ClaudeSession::new(now);
        for e in events {
            x.apply(&nterm_claude::protocol::parse_json(e).unwrap(), now);
        }
        x
    }

    #[test]
    fn agents_tab_shows_effort_nesting_and_what_it_waits_for() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let x = session(
            &[
                r#"{"hook_event_name":"SessionStart","source":"startup","model":"claude-opus-5-6"}"#,
                r#"{"hook_event_name":"PreToolUse","agent_id":"p","agent_type":"Plan","tool_name":"Agent","tool_use_id":"t","tool_input":{"subagent_type":"Explore","description":"Look closer"}}"#,
                r#"{"hook_event_name":"SubagentStart","agent_id":"k","agent_type":"Explore"}"#,
                r#"{"hook_event_name":"PreToolUse","agent_id":"k","agent_type":"Explore","tool_name":"Read","tool_input":{"file_path":"/a/b.rs"},"model":"claude-haiku-5-5","effort":{"level":"low"}}"#,
                r#"{"hook_event_name":"SubagentStart","agent_id":"w1","agent_type":"workflow-subagent"}"#,
                r#"{"hook_event_name":"Stop","background_tasks":[{"id":"w","type":"workflow","name":"docs-check"},{"id":"p","type":"subagent"}],
                    "statusline":{"model":{"id":"claude-opus-5-6"},"effort":{"level":"medium"},"fast_mode":true,"prompt_cache":{"expires_at":1800000300}}}"#,
            ],
            now,
        );
        let (text, _) = agents_text(&Usage::default(), &[&x], &[], now);
        let has = |line: &str| assert!(text.iter().any(|t| t.starts_with(line)), "{line:?} in {text:#?}");
        has("  waiting on 1 agent, 1 workflow · ");
        has("  Opus 5.6 · medium · fast · up ");
        has("  ○ workflow docs-check: 1 running");
        has("  ○ Plan · ");
        has("    ○ Explore · Haiku 5.5 · low  Look closer · ");
        has("      └ Read b.rs");
        assert!(!text.iter().any(|t| t.contains("out of date") || t.contains("cold")));

        // Silent for too long: it says for how long, and only that.
        let mut quiet = x.clone();
        quiet.mark_quiet(now + Duration::from_secs(1000), Duration::from_secs(900));
        let (text, _) = agents_text(&Usage::default(), &[&quiet], &[], now);
        assert!(text.contains(&"  no news for 16m".to_string()) && text.iter().any(|t| t.starts_with("○ tab")), "{text:#?}");

        // Idle with the conversation out of the cache.
        let mut idle = x.clone();
        idle.apply(&nterm_claude::protocol::parse_json(r#"{"hook_event_name":"Stop","background_tasks":[]}"#).unwrap(), now);
        let (text, _) = agents_text(&Usage::default(), &[&idle], &[], now + Duration::from_secs(301));
        assert!(text.iter().any(|t| t.contains(" · cache cold · ")), "{text:#?}");
    }

    const NOW: SystemTime = SystemTime::UNIX_EPOCH;

    fn show(rows: &[AgentRow], now: SystemTime) -> (Vec<String>, Content) {
        let p = Palette::from_theme(&nterm_config::ThemeConfig::default().resolve());
        let c = agents(&p, &Usage::default(), rows, &[], 52, now);
        (text(&c), c)
    }

    /// What a click on the row that starts with `line` does.
    fn click(line: &str, (text, c): &(Vec<String>, Content)) -> Option<Do> {
        let i = text.iter().position(|t| t.starts_with(line)).unwrap_or_else(|| panic!("{line:?} in {text:#?}"));
        c.action(SideHit::Row(i))
    }

    const ASKS: &str = r#"{"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion","tool_use_id":"q","tool_input":{"questions":[
        {"question":"Which of the two databases should the new service write to while the old one is still being read?","options":[{"label":"Postgres"},{"label":"Both"}]},
        {"question":"And later?","options":[]}]}}"#;

    #[test]
    fn an_open_question_shows_with_its_options() {
        let x = session(&[r#"{"hook_event_name":"UserPromptSubmit","prompt":"add a service"}"#, ASKS], NOW);
        let shown = show(&[row(&x)], NOW);
        let at = shown.0.iter().position(|t| t == "  Question · 0s").unwrap();
        assert_eq!(
            shown.0[at + 1..at + 6],
            ["  Which of the two databases should the new service", "  write to while the old one is still being read?", "  1. Postgres", "  2. Both", "  +1 question"]
        );
        // Any of it brings you to the pane, and nothing says the same twice.
        for line in ["  Which", "  1. Postgres", "  2. Both"] {
            assert_eq!(click(line, &shown), Some(Do::FocusPane(1)));
        }
        assert!(!shown.0.iter().any(|t| t.contains("▸ Question") || t.contains("add a service")), "{:#?}", shown.0);
        // Answered: it's gone.
        let mut x = x;
        x.apply(&nterm_claude::protocol::parse_json(r#"{"hook_event_name":"PostToolUse","tool_name":"AskUserQuestion","tool_use_id":"q"}"#).unwrap(), NOW);
        assert!(!show(&[row(&x)], NOW).0.iter().any(|t| t.contains("Postgres")));
    }

    /// Two questions, the first long and for one option, the second for any number.
    fn two_questions() -> (ClaudeSession, Option<Answering>, Ask) {
        let file = r#"{"session_id":"s","questions":[
            {"question":"Which of the two databases should the new service write to while the old one is still being read?","header":"Db","multiSelect":false,
             "options":[{"label":"Postgres","description":"One place, but the old service has to learn to read from it before anything else can go on."},{"label":"Both","description":null}]},
            {"question":"What else?","header":null,"multiSelect":true,"options":[{"label":"Index","description":"Faster"},{"label":"Log\u001b[2K","description":"More to see"}]}]}"#;
        let ask = Ask::parse("s.1.ask".into(), file.as_bytes(), "s").unwrap();
        let asks = ASKS.replace("{\"hook_event_name\"", "{\"session_id\":\"s\",\"hook_event_name\"").replace("And later?", "What else?");
        let x = session(&[&asks], NOW);
        let mut a = None;
        crate::answering::follow(&mut a, Some(&x), true, NOW);
        let open = a.as_mut().unwrap().look().unwrap();
        a.as_mut().unwrap().found(open, Some(ask.clone()));
        (x, a, ask)
    }

    #[test]
    fn a_question_is_answered_with_a_pick_and_then_send() {
        let (x, mut a, ask) = two_questions();
        fn view(x: &ClaudeSession, a: &Option<Answering>) -> (Vec<String>, Content) {
            let shown = show(&[AgentRow { answering: a.as_ref(), ..row(x) }], NOW);
            let at = shown.0.iter().position(|t| t == "  Question · 0s").unwrap();
            assert!(shown.0[at + 1].starts_with("  1 of 2"));
            shown
        }
        let button = |(text, c): &(Vec<String>, Content), j: usize| c.action(SideHit::Button(text.iter().position(|t| t.starts_with('[')).unwrap(), j));
        let before = view(&x, &a);
        let at = before.0.iter().position(|t| t == "  1 of 2").unwrap();
        assert_eq!(
            before.0[at..at + 16],
            [
                "  1 of 2",
                "  Which of the two databases should the new service",
                "  write to while the old one is still being read?",
                "  ○ Postgres",
                "    One place, but the old service has to learn to",
                "    read from it before anything else can go on.",
                "  ○ Both",
                "  2 of 2",
                "  What else?",
                "  pick any number",
                "  ☐ Index",
                "    Faster",
                "  ☐ Log?[2K",
                "    More to see",
                "",
                "[Send][Other: in the pane]",
            ]
        );
        // Around the options a click goes to the pane, and there's nothing to send yet.
        let pane = Some(Do::FocusPane(1));
        for line in ["  1 of 2", "  Which of", "  write to", "  What else?"] {
            assert_eq!(click(line, &before), pane, "{line}");
        }
        assert_eq!((button(&before, 0), button(&before, 1)), (None, pane.clone()));
        // An option and its description pick it.
        for (line, question, option) in [("  ○ Both", 0, 1), ("    read from it", 0, 0), ("  ☐ Log", 1, 1), ("    Faster", 1, 0)] {
            let Some(Do::Choose { pane: 1, ask: id, question: q, option: o }) = click(line, &before) else { panic!("{line}") };
            assert_eq!((id.as_path(), q, o), (ask.id(), question, option));
            a.as_mut().unwrap().choose(&id, q, o);
        }
        let picked = view(&x, &a);
        assert_eq!(picked.0[at + 3..at + 14].iter().filter(|t| t.contains(['●', '☑'])).collect::<Vec<_>>(), ["  ● Postgres", "  ☑ Index", "  ☑ Log?[2K"]);
        // Nothing moved: a double click hits what the first one did.
        assert_eq!(picked.0.len(), before.0.len());
        assert_eq!(button(&picked, 0), Some(Do::Answer { pane: 1, ask: ask.id().into() }));

        // Sent: no second time, and every click goes to the pane.
        let a_ = a.as_mut().unwrap();
        assert!(a_.send(ask.id()).is_some());
        let sent = view(&x, &a);
        assert_eq!((sent.0.len(), button(&sent, 0), click("  ○ Both", &sent)), (before.0.len(), None, pane.clone()));
        assert!(sent.0.contains(&"[Sent][Other: in the pane]".to_string()));
        a.as_mut().unwrap().not_taken(ask.id());
        let over = view(&x, &a);
        assert_eq!((click("  Claude didn't take that: answer it in the pane", &over), button(&over, 0)), (pane.clone(), pane));
        // Without its file it's as before.
        assert!(!show(&[row(&x)], NOW).0.iter().any(|t| t.starts_with('[') || t.contains('○')));
    }

    #[test]
    fn a_click_counts_for_what_was_there_when_you_aimed() {
        use nterm_render::{Layout, SidePanelView};
        let (x, mut a, ask) = two_questions();
        // Above it a session whose agent runs a tool, or is between two.
        let other = |busy: bool| {
            let agent = |name: &str| format!(r#"{{"hook_event_name":"{name}","agent_id":"a1","agent_type":"Explore","tool_name":"Read","tool_use_id":"r","tool_input":{{"file_path":"/a/b"}}}}"#);
            let events = [r#"{"hook_event_name":"UserPromptSubmit","prompt":"go"}"#.to_string(), agent("SubagentStart"), agent("PreToolUse"), agent("PostToolUse")];
            session(&events[..if busy { 3 } else { 4 }].iter().map(String::as_str).collect::<Vec<_>>(), NOW)
        };
        let r = Rect { x: 0.0, y: 0.0, w: 400.0, h: 1000.0 };
        let layout = Layout { width: 400.0, height: 1000.0, scale: 1.0, cell_w: 7.0, cell_h: 16.0, tab_bar: r, status: r, grid: r, content: r, side: r, cols: 1, lines: 1 };
        let drawn = |a: &Option<Answering>, busy: bool| {
            let c = show(&[row(&other(busy)), AgentRow { answering: a.as_ref(), ..row(&x) }], NOW).1;
            let hits = layout.side_panel_items(&SidePanelView { items: c.items.clone(), ..Default::default() });
            c.controls(hits)
        };
        let at = |shown: &[(Rect, Do)], y: f32| shown.iter().find(|(r, _)| r.contains(40.0, y)).map(|(_, c)| c.clone());
        let last = Do::Choose { pane: 1, ask: ask.id().into(), question: 1, option: 1 };
        let send = Do::Answer { pane: 1, ask: ask.id().into() };
        let start = Instant::now();
        let ms = |ms| start + Duration::from_millis(ms);

        let mut shown = Shown::default();
        let before = drawn(&a, true);
        shown.note(before.clone(), ms(0));
        let middle = |c: &Do, shown: &[(Rect, Do)]| shown.iter().find(|(_, d)| d == c).map(|(r, _)| r.y + r.h / 2.0).unwrap();
        assert!(!shown.is_steady(40.0, middle(&last, &before), &last, ms(100)), "it has only just come up");
        // Picking moves nothing, so Send can follow at once.
        for (q, o) in [(0, 0), (1, 0)] {
            a.as_mut().unwrap().choose(ask.id(), q, o);
        }
        shown.note(drawn(&a, true), ms(1000));
        assert!(shown.is_steady(40.0, middle(&send, &before), &send, ms(1050)));

        // The other session's agent is done with its tool: all goes up by a line, and
        // Send is where the last option was.
        let after = drawn(&a, false);
        let y = (0..1000).map(|y| y as f32 + 0.5).find(|y| at(&before, *y) == Some(last.clone()) && at(&after, *y) == Some(send.clone())).unwrap();
        assert!(shown.is_steady(40.0, y, &last, ms(2000)) && !shown.is_steady(40.0, y, &send, ms(2000)), "nor before that is drawn");
        shown.note(after.clone(), ms(2000));
        assert!(!shown.is_steady(40.0, y, &send, ms(2100)));
        // What stayed under the pointer still counts.
        let same = (0..1000).map(|y| y as f32 + 0.5).find(|y| at(&before, *y) == Some(send.clone()) && at(&after, *y) == Some(send.clone())).unwrap();
        assert!(shown.is_steady(40.0, same, &send, ms(2100)));
        // Drawn again and again, it's steady from when it came there.
        shown.note(after.clone(), ms(2300));
        assert!(!shown.is_steady(40.0, y, &send, ms(2399)) && shown.is_steady(40.0, y, &send, ms(2400)));
        shown.note(after, ms(2500));
        assert_eq!(shown.0.len(), 1, "older ones are forgotten");
    }

    #[test]
    fn a_question_too_long_to_show_in_full_is_for_the_pane() {
        let ask = two_questions().2;
        let lines = ask_lines(&ask, 50).len();
        assert!(ask_fits(&ask, 52, lines + 3) && !ask_fits(&ask, 52, lines + 2));
        assert!(!ask_fits(&ask, 20, lines + 3), "a narrow panel takes more lines");
    }

    #[test]
    fn long_questions_are_cut() {
        assert_eq!(wrap("one two three four", 9, 3), ["one two", "three", "four"]);
        assert_eq!(wrap("one two three four", 9, 2), ["one two", "three…"]);
        assert_eq!(wrap("eleven chars", 6, 2), ["eleven", "chars"]);
        assert_eq!(wrap("abcdefgh", 3, 2), ["abc", "de…"]);
        // Chinese, Japanese and Korean characters take two cells.
        assert_eq!(wrap("移行はオンラインで実行しますか", 9, 3), ["移行はオ", "ンライン", "で実行し…"]);
        assert_eq!(wrap("OLD か NEW", 6, 3), ["OLD か", "NEW"]);
        assert!(wrap(" ", 9, 3).is_empty());
        let option = |i: usize| nterm_claude::protocol::QuestionOption { label: format!("option {i}") };
        let q = Question { question: Some("Which?".into()), multi_select: true, options: (0..7).map(option).collect(), ..Default::default() };
        let lines = question_lines(&[q], 50);
        assert_eq!((lines.len(), lines.last()), (7, Some(&("+2 options · pick any number".to_string(), false))));
    }

    #[test]
    fn an_idle_session_shows_what_came_of_it_and_stays_short() {
        let stop = r#"{"hook_event_name":"Stop","last_assistant_message":"The redirect works again.","statusline":{"cost":{"total_cost_usd":2.0}}}"#;
        let prompt = r#"{"hook_event_name":"UserPromptSubmit","prompt":"fix the login","statusline":{"cost":{"total_cost_usd":1.25}}}"#;
        let working = session(&[prompt], NOW);
        assert!(show(&[row(&working)], NOW).0.contains(&"  “fix the login”".to_string()));
        let done = session(&[prompt, stop], NOW);
        // Hours later, when the hour's strip is empty.
        let shown = show(&[row(&done)], NOW + Duration::from_secs(2 * 3600));
        let at = shown.0.iter().position(|t| t.starts_with("○ tab")).unwrap();
        assert_eq!(shown.0[at + 1..], ["  The redirect works again.", "  idle · 2h00m · $2.00 (+$0.75)", ""]);
        assert_eq!(click("  The redirect", &shown), Some(Do::FocusPane(1)));
        // Unread, it stands out from the idle ones.
        let shown = show(&[AgentRow { unread: true, ..row(&done) }], NOW);
        assert!(shown.0.contains(&"✓ tab".to_string()), "{:#?}", shown.0);
        // A turn that failed says why instead.
        let failed = session(&[prompt, stop, r#"{"hook_event_name":"StopFailure","error":"overloaded"}"#], NOW);
        let shown = show(&[AgentRow { unread: true, ..row(&failed) }], NOW).0;
        assert!(shown.contains(&"✕ tab".to_string()) && shown.contains(&"  ✕ overloaded".to_string()) && !shown.iter().any(|t| t.contains("redirect")), "{shown:#?}");
    }

    #[test]
    fn costs_add_up_and_restart_with_your_prompt() {
        let events = |cost: f64| format!(r#"{{"hook_event_name":"PreToolUse","tool_name":"Read","statusline":{{"cost":{{"total_cost_usd":{cost}}}}}}}"#);
        let prompt = r#"{"hook_event_name":"UserPromptSubmit","prompt":"go on"}"#;
        let a = session(&[&events(4.0), prompt, &events(4.5)], NOW);
        let b = session(&[&events(1.25)], NOW);
        let header = |rows: &[AgentRow]| {
            let c = show(rows, NOW).1;
            c.items.iter().filter_map(|i| if let SideItem::Section(t) = i { Some(t.clone()) } else { None }).next_back().unwrap()
        };
        assert_eq!(header(&[row(&a), row(&b)]), "SESSIONS (2) · ≈ $5.75 at list prices");
        assert_eq!(header(&[row(&a)]), "SESSIONS (1)", "the session says it itself");
        let new = ClaudeSession::new(NOW);
        assert_eq!(header(&[row(&new), row(&new)]), "SESSIONS (2)");
        assert!(show(&[row(&a)], NOW).0.contains(&"  +$0.50 since “go on”".to_string()));
    }

    fn repo(root: &str, branch: &str, pr: Option<u64>) -> nterm_git::RepoStatus {
        nterm_git::RepoStatus {
            root: root.into(),
            name: "nterm".into(),
            head: nterm_git::Head::Branch(branch.into()),
            remote: None,
            pr: pr.map(|number| nterm_git::PullRequest { number, title: String::new(), draft: false, url: format!("https://pr/{number}") }),
            checks: pr.map(|_| nterm_git::Checks::from_counts(3, 0, 0)),
            github_error: None,
        }
    }

    #[test]
    fn the_repository_line_opens_the_pull_request() {
        let x = ClaudeSession::new(NOW);
        let with = |repo| show(&[AgentRow { repo: Some(repo), ..row(&x) }], NOW);
        let shown = with(repo("/a", "fix", Some(12)));
        assert_eq!(click("  ⎇  nterm fix  #12 ✓", &shown), Some(Do::OpenUrl("https://pr/12".into())));
        assert_eq!(click("  ⎇  nterm fix", &with(repo("/a", "fix", None))), Some(Do::FocusPane(1)));
    }

    /// What agents started with Ctrl+Shift+N get: a worktree and a branch with a long name.
    #[test]
    fn the_pull_request_always_fits() {
        let p = Palette::from_theme(&nterm_config::ThemeConfig::default().resolve());
        let line = |repo: &nterm_git::RepoStatus, width| repo_line(repo, &p, width).iter().map(|(t, ..)| t.as_str()).collect::<String>();
        let name = crate::claude::worktree_name("Fix the login redirect in the new Safari");
        let mut agent = repo(&format!("/src/nterm/.claude/worktrees/{name}"), &format!("worktree-{name}"), Some(12));
        agent.name = name;
        assert_eq!(line(&agent, 50), "⎇  nterm worktree-fix-the-login-redirect-in  #12 ✓");
        assert_eq!(line(&agent, 40), "⎇  nterm worktree-fix-the-login-…  #12 ✓");
        agent.checks = Some(nterm_git::Checks::from_counts(3, 1, 0));
        for width in [24, 30, 50, 80] {
            let line = line(&agent, width);
            assert!(line.ends_with("  #12 ✗ 1 failing") && cells(&line) <= width, "{line}");
        }
        let long = nterm_git::RepoStatus { name: "payments-gateway-service".into(), ..repo("/a", "feature/PAY-1234-retry-webhooks-with-backoff", Some(1234)) };
        assert_eq!(line(&long, 50), "⎇  payments-gateway-service feature/PAY-…  #1234 ✓");
        // As the panel shows it.
        let x = ClaudeSession::new(NOW);
        let shown = show(&[AgentRow { repo: Some(agent), ..row(&x) }], NOW).0;
        assert!(shown.iter().any(|t| t.ends_with("…  #12 ✗ 1 failing") && cells(t) <= 52), "{shown:#?}");
    }

    #[test]
    fn a_repository_line_that_only_repeats_the_title() {
        let none = |branch| repo("/a", branch, None);
        assert!(only_repeats(&none("fix"), &["Fix it", "~/src/nterm (fix)"]));
        assert!(only_repeats(&none("main"), &["~/src/nterm"]));
        assert!(!only_repeats(&none("fix"), &["~/src/nterm"]), "the branch is news");
        assert!(!only_repeats(&none("fix"), &["prefix nterm"]));
        assert!(!only_repeats(&none("main"), &["Fix the login"]), "so is the repository");
        assert!(!only_repeats(&repo("/a", "fix", Some(1)), &["nterm fix"]), "and a pull request");
    }

    #[test]
    fn sessions_in_the_same_checkout_point_to_each_other() {
        let (x, mut ended) = (ClaudeSession::new(NOW), ClaudeSession::new(NOW));
        ended.end(NOW);
        let at = |pane, place, session, root| AgentRow { pane, place, repo: Some(repo(root, "main", None)), ..row(session) };
        let shared = |rows: &[AgentRow]| shared_checkouts(rows).into_iter().map(|s| s.map(|(p, t)| format!("{p}: {t}"))).collect::<Vec<_>>();
        let some = |s: &str| Some(s.to_string());
        let rows = [at(1, (1, None), &x, "/a"), at(2, (2, None), &x, "/a-worktree"), at(3, (3, Some(2)), &x, "/a"), AgentRow { repo: None, ..row(&x) }];
        assert_eq!(shared(&rows), [some("3: tab 3, pane 2"), None, some("1: tab 1"), None]);
        assert_eq!(click("  same checkout as tab 3, pane 2", &show(&rows, NOW)), Some(Do::FocusPane(3)));
        // Next to each other in one tab; and three of them, one after the other.
        assert_eq!(shared(&[at(1, (1, Some(1)), &x, "/a"), at(2, (1, Some(2)), &x, "/a")]), [some("2: pane 2"), some("1: pane 1")]);
        let three = [1, 2, 3].map(|i| at(i, (i as usize, None), &x, "/a"));
        assert_eq!(shared(&three), [some("2: tab 2 and 1 more"), some("3: tab 3 and 1 more"), some("1: tab 1 and 1 more")]);
        // One that ended is in nobody's way.
        assert_eq!(shared(&[at(1, (1, None), &x, "/a"), at(2, (2, None), &ended, "/a")]), [None, None]);
    }

    #[test]
    fn outdated_hooks_get_one_line_and_a_button() {
        let now = SystemTime::now();
        let wsl = HookPlace::Wsl("Ubuntu".into());
        let (text, c) = agents_text(&Usage::default(), &[], &[wsl.clone(), HookPlace::Elsewhere], now);
        assert_eq!(text[0], "Claude hooks are out of date  Ubuntu, another machine");
        assert_eq!(text[1], "[Update]");
        assert_eq!(c.action(SideHit::Button(1, 0)), Some(Do::UpdateHooks(vec![wsl])));
        // Nothing nterm can do about a server's.
        let (text, _) = agents_text(&Usage::default(), &[], &[HookPlace::Elsewhere], now);
        assert_eq!((text[0].as_str(), text.contains(&"[Update]".to_string())), ("Claude hooks are out of date  another machine", false));
    }

    #[test]
    fn usage_from_the_status_line_replaces_the_error() {
        let now = SystemTime::now();
        let failed = Usage { error: Some("Claude login expired".into()), ..Default::default() };
        let covered = Usage { seen_at: Some(now - Duration::from_secs(5)), ..failed.clone() };
        assert!(agents_text(&failed, &[], &[], now).0.contains(&"Claude login expired".to_string()));
        assert!(agents_text(&covered, &[], &[], now).0.contains(&"from Claude's status line · 5s ago".to_string()));
    }

    #[test]
    fn background_work_shows_lower_and_dimmer_in_the_strip() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut x = ClaudeSession::new(now);
        x.timeline = [(now - Duration::from_secs(7200), Status::Working), (now - Duration::from_secs(1800), Status::Background)].into();
        let p = Palette::from_theme(&nterm_config::ThemeConfig::default().resolve());
        let strip = activity_strip(&p, &x, now);
        assert_eq!((strip[0].0.as_str(), strip[1].0.as_str()), ("▆".repeat(15).as_str(), "▃".repeat(15).as_str()));
        assert_ne!(strip[0].1, strip[1].1);
        assert_eq!(strip[2].0, " 50% busy · 1h", "waiting isn't being busy");
    }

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
    fn runner_hosts() {
        use nterm_git::runners::{Host, Runner, Snapshot};
        let r = |name: &str, busy: bool, online: bool| Runner { org: "acme".into(), id: 7, name: name.into(), online, busy, labels: Vec::new(), busy_since: None, busy_today: Duration::from_secs(if busy { 3900 } else { 0 }) };
        let snap = Snapshot {
            hosts: vec![Host { name: "run3".into(), runners: vec![r("run3-01", true, true), r("run3-02", false, true), r("run3-03", false, false)], series: vec![None, Some(0), Some(1), Some(3)] }],
            checked: Some(SystemTime::now()),
            ..Default::default()
        };
        let text = |c: &Content| c.items.iter().map(|i| match i { SideItem::Line { spans, .. } => spans.iter().map(|s| s.0.as_str()).collect::<String>(), _ => String::new() }).collect::<Vec<_>>().join("\n");
        let p = Palette::from_theme(&nterm_config::Theme::default());
        let closed = runners(&p, &snap, &Default::default(), SystemTime::now());
        let t = text(&closed);
        assert!(t.contains("1 of 3 busy · 1 offline · 1h05m today"), "{t}");
        assert!(t.contains("▸ run3  ■■■□□□□□  1/3 · 1h05m · 1 off"), "{t}");
        assert!(t.contains("● run3-01  busy · 1h05m today  acme") && !t.contains("run3-02"), "{t}");
        assert!(t.contains("+2 idle or offline"));
        // Under the host: a gap, none busy, one of three, all three.
        assert!(t.contains(" ▁▄█"), "{t}");
        assert!(closed.rows.contains(&Some(Do::ToggleHost("run3".into()))));
        assert!(closed.rows.contains(&Some(Do::OpenUrl("https://github.com/organizations/acme/settings/actions/runners/7".into()))));
        let open = runners(&p, &snap, &["run3".to_string()].into(), SystemTime::now());
        let t = text(&open);
        assert!(t.contains("▾ run3") && t.contains("○ run3-02  idle") && t.contains("✕ run3-03  offline"), "{t}");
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
    fn folder_of_repos() {
        let p = Palette::from_theme(&nterm_config::Theme::default());
        let snap: Result<Snapshot, String> = Err("fatal: not a git repository".into());
        let repos = vec!["go-order".to_string(), "go-risk".to_string()];
        let c = git(&p, &GitInfo { status: None, snap: Some(&snap), ready: true, marked: true, viewer: false, shell: ProfileKind::Unix, loading: false, dir: Some("/home/me/src/org"), pinned: false, repos: &repos });
        let picks: Vec<Do> = c.rows.iter().flatten().cloned().collect();
        assert_eq!(picks, [Do::PickRepo("/home/me/src/org/go-order".into()), Do::PickRepo("/home/me/src/org/go-risk".into())]);
        assert_eq!(short("/home/me/src/org"), "~/src/org");
    }

    #[test]
    fn changed_files_open_beside_a_busy_pane() {
        let snap = Snapshot { root: Some("/src/a".into()), ..Default::default() };
        let at = |ready, marked, dir| GitInfo { status: None, snap: None, ready, marked, viewer: false, shell: ProfileKind::Unix, loading: false, dir: Some(dir), pinned: false, repos: &[] };
        let file = |code: &str, path: &str| Change { code: code.into(), path: path.into() };
        let typed = |cmd: &str| Some(Do::Run(cmd.into()));
        let view = |args: &str| Some(Do::View { dir: "/src/a".into(), args: args.split('|').map(str::to_string).collect() });
        let idle = at(true, true, "/src/a");
        assert_eq!(show_change(&idle, &snap, &file(" M", "b/c.rs")), typed("git diff HEAD -- b/c.rs"));
        // Claude runs there, or may, for all nterm knows: nothing is typed.
        let diff = view("--literal-pathspecs|diff|HEAD|--|b/c.rs");
        assert_eq!(show_change(&at(false, true, "/src/a"), &snap, &file(" M", "b/c.rs")), diff);
        assert_eq!(show_change(&at(true, false, "/src/a"), &snap, &file(" M", "b/c.rs")), diff);
        // The path wouldn't be right there.
        assert_eq!(show_change(&at(true, true, "/src/a/b"), &snap, &file(" M", "b/c.rs")), diff);
        assert_eq!(show_change(&GitInfo { pinned: true, ..at(true, true, "/src/a") }, &snap, &file(" M", "b/c.rs")), diff);
        // Names that a shell would read differently never go through one.
        for name in ["it's.rs", "a b.rs", "$(touch x)", "a\"b", "Ж.rs", "a;b"] {
            assert_eq!(show_change(&idle, &snap, &file(" M", name)), view(&format!("--literal-pathspecs|diff|HEAD|--|{name}")));
        }
        // New files and folders, and a repository without a commit.
        assert_eq!(show_change(&idle, &snap, &file("??", "new.rs")), view("diff|--no-index|--|/dev/null|new.rs"));
        assert_eq!(show_change(&idle, &snap, &file("??", "-")), view("diff|--no-index|--|/dev/null|./-"));
        assert_eq!(show_change(&idle, &snap, &file("??", "new/")), view("--literal-pathspecs|-p|ls-files|--others|--exclude-standard|--|new/"));
        let first = Snapshot { unborn: true, ..snap.clone() };
        assert_eq!(show_change(&idle, &first, &file("A ", "a.rs")), typed("git diff --cached -- a.rs"));
        assert!(same_dir("C:/Src/a", r"c:\src\a\") && !same_dir("/Src", "/src"));
    }

    #[test]
    fn quotes() {
        assert_eq!(quote("src/app.rs"), "src/app.rs");
        assert_eq!(quote("my file.txt"), "\"my file.txt\"");
    }

    /// What the git panel shows for a repository with something to do for every button,
    /// and what its buttons do.
    fn git_buttons(g: GitInfo) -> (Content, Vec<(String, Option<Do>)>) {
        let snap: Result<Snapshot, String> = Ok(Snapshot {
            branch: "main".into(),
            changes: vec![Change { code: " M".into(), path: "a.rs".into() }],
            branches: vec!["main".into(), "dev".into()],
            commits: vec![("abc123".into(), "Fix it".into(), "1 hour ago".into())],
            stashes: 1,
            ..Default::default()
        });
        let c = git(&Palette::from_theme(&nterm_config::Theme::default()), &GitInfo { snap: Some(&snap), ..g });
        let labels = c.items.iter().filter_map(|i| if let SideItem::Buttons(b) = i { Some(b) } else { None }).flatten().map(|b| b.0.clone());
        let buttons = labels.zip(c.buttons.iter().flatten().cloned()).collect();
        (c, buttons)
    }

    fn line_text(item: &SideItem) -> String {
        if let SideItem::Line { spans, .. } = item { spans.iter().map(|s| s.0.as_str()).collect() } else { String::new() }
    }

    #[test]
    fn git_commands_run_in_the_picked_repository() {
        let at = |pinned| GitInfo { status: None, snap: None, ready: true, marked: true, viewer: false, shell: ProfileKind::Wsl, loading: false, dir: Some("/src/my org/api"), pinned, repos: &[] };
        for (pinned, git) in [(false, "git"), (true, "git -C '/src/my org/api'")] {
            let (c, buttons) = git_buttons(at(pinned));
            let run = |args: &str| Some(Do::Run(format!("{git} {args}")));
            for (label, does) in [
                ("Fetch", run("fetch --prune")),
                ("Pull", run("pull --ff-only")),
                ("Push", run("push")),
                ("Status", run("status")),
                ("Diff", run("diff")),
                ("Log", run("log --oneline --graph --decorate -n 30")),
                ("Commit…", Some(Do::Commit(git.into()))),
                ("Stash", run("stash push -u")),
                ("Pop", run("stash pop")),
            ] {
                assert_eq!(buttons.iter().find(|b| b.0 == label).unwrap().1, does, "{label}");
            }
            assert!(c.rows.contains(&run("switch dev")) && c.rows.contains(&run("show --stat abc123")));
        }
        assert_eq!(commits("git -C /src/api", "Fix it")[2].1, r#"git -C /src/api add -A && git -C /src/api commit -m "Fix it""#);
        assert_eq!(commits("git -C /src/api", "Fix")[0].1, r#"git -C /src/api commit -am "Fix""#);
        assert_eq!(commits("git", "Fix")[1].1, r#"git commit -m "Fix""#);
    }

    #[test]
    fn a_folder_is_quoted_for_its_shell() {
        use ProfileKind::*;
        for (shell, dir, typed) in [
            (Wsl, "/src/api", "/src/api"),
            (Unix, "/src/it's $HOME", r"'/src/it'\''s $HOME'"),
            (PowerShell, r"C:\src\api", r"C:\src\api"),
            (PowerShell, r"C:\my src\it's", r"'C:\my src\it''s'"),
            (Cmd, r"C:\my src\a&b", r#""C:\my src\a&b""#),
            (GitBash, r"C:\src\api", r"'C:\src\api'"),
            // `wsl` was typed there.
            (PowerShell, "/src/it's", r"'/src/it'\''s'"),
            (Wsl, "/src/a\n\u{3}b", "'/src/a  b'"),
            (Cmd, "/my src", "'/my src'"),
        ] {
            assert_eq!(git_in(shell, dir), format!("git -C {typed}"), "{shell:?}");
        }
    }

    #[test]
    fn without_marked_prompts_git_only_shows() {
        let at = |ready, marked, viewer, pinned| GitInfo { status: None, snap: None, ready, marked, viewer, shell: ProfileKind::Wsl, loading: false, dir: Some("/src/api"), pinned, repos: &[] };
        let says = |c: &Content, text: &str| c.items.iter().any(|i| line_text(i).contains(text));
        // A shell that may be running Claude for all nterm knows, and git's own split.
        for (g, why) in [(at(true, false, false, false), "No shell integration"), (at(false, false, false, true), "No shell integration"), (at(false, false, true, false), "only shows git")] {
            let (c, buttons) = git_buttons(g);
            let actions: Vec<Do> = c.rows.iter().flatten().cloned().chain(buttons.iter().filter_map(|b| b.1.clone())).collect();
            assert!(!actions.iter().any(|a| matches!(a, Do::Run(_) | Do::Commit(_))), "{actions:?}");
            // Nothing that changes something runs in the split either.
            let mut shown: Vec<String> = actions.iter().filter_map(|a| if let Do::View { dir, args } = a { Some(format!("{dir} {}", args.join(" "))) } else { None }).collect();
            shown.sort();
            assert_eq!(shown, ["/src/api --literal-pathspecs diff HEAD -- a.rs", "/src/api diff", "/src/api log --oneline --graph --decorate -n 30", "/src/api show --stat abc123", "/src/api status"]);
            assert!(says(&c, why), "{why}");
        }
        // A busy pane whose shell does mark them keeps its buttons off.
        let (c, buttons) = git_buttons(at(false, true, false, true));
        assert!(buttons.iter().all(|b| matches!(b.1, None | Some(Do::Refresh))));
        assert!(says(&c, "Pane busy"));
        let title = |args: &str| view_title(&args.split(' ').map(str::to_string).collect::<Vec<_>>());
        assert_eq!((title("diff HEAD -- b/c.rs"), title("log -n 30")), ("b/c.rs".into(), "git log".into()));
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
        let c = git(&p, &GitInfo { status: None, snap: Some(&snap), ready: true, marked: true, viewer: false, shell: ProfileKind::Unix, loading: false, dir: None, pinned: false, repos: &[] });
        let actions: Vec<Do> = c.rows.iter().flatten().cloned().collect();
        assert!(actions.contains(&Do::Run("git diff HEAD -- a.rs".into())));
        assert!(actions.contains(&Do::Run("git switch dev".into())));
        // Busy pane: nothing runs.
        let c = git(&p, &GitInfo { status: None, snap: Some(&snap), ready: false, marked: true, viewer: false, shell: ProfileKind::Unix, loading: false, dir: None, pinned: false, repos: &[] });
        assert!(!c.rows.iter().flatten().any(|a| matches!(a, Do::Run(_))));
        assert_eq!(c.items.len(), c.rows.len());
        assert_eq!(c.items.len(), c.buttons.len());
    }
}
