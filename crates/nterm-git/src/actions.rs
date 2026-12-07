//! GitHub Actions runs and deployments for the CI side panel.
//!
//! [`ActionsWatcher`] polls the repositories it's given on one background
//! thread, and only while the panel is showing: every 15 seconds while
//! something runs, every minute otherwise. Deployment states that can't change
//! any more are remembered, and unchanged lists come back as free 304s.
//!
//! Besides the repositories it's given, it can list every repository the
//! token sees that was pushed to lately ([`ActionsWatcher::set_discover`]) and
//! show those that have workflow runs or deployments.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::GitHubRepo;
use crate::github::GitHubClient;

const BUSY_EVERY: Duration = Duration::from_secs(15);
const QUIET_EVERY: Duration = Duration::from_secs(60);
const RUNS: usize = 8;
const DEPLOYMENTS: usize = 4;
/// How often to list the token's repositories again.
const DISCOVER_EVERY: Duration = Duration::from_secs(10 * 60);
/// Repositories pushed to longer ago than this aren't listed.
const DISCOVER_WITHIN: Duration = Duration::from_secs(30 * 24 * 3600);
/// At most this many listed repositories, most recently pushed first.
const DISCOVER_MAX: usize = 15;

/// One workflow run.
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub id: u64,
    /// The workflow's name, e.g. "CI".
    pub workflow: String,
    /// The commit message's first line or the PR title.
    pub title: String,
    pub branch: String,
    /// What triggered it: push, pull_request, workflow_dispatch, …
    pub event: String,
    pub actor: String,
    pub number: u64,
    pub state: RunState,
    pub url: String,
    pub started_at: Option<SystemTime>,
    pub updated_at: Option<SystemTime>,
    /// For runs in progress: each job and the step it's on.
    pub jobs: Vec<Job>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Queued,
    Running,
    Success,
    Failure,
    Cancelled,
    Skipped,
    /// Waiting on an approval or another gate.
    Waiting,
}

impl RunState {
    fn from(status: &str, conclusion: Option<&str>) -> Self {
        match (status, conclusion) {
            ("completed", Some("success")) => Self::Success,
            ("completed", Some("cancelled")) => Self::Cancelled,
            ("completed", Some("skipped" | "neutral")) => Self::Skipped,
            ("completed", _) => Self::Failure,
            ("in_progress", _) => Self::Running,
            ("waiting" | "action_required", _) => Self::Waiting,
            _ => Self::Queued,
        }
    }

    pub fn active(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Waiting)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub name: String,
    pub state: RunState,
    /// The step running now, or the one that failed.
    pub step: Option<String>,
    pub steps_done: usize,
    pub steps: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Deployment {
    pub id: u64,
    pub environment: String,
    /// Branch, tag or sha deployed.
    pub reference: String,
    pub sha: String,
    pub creator: String,
    pub created_at: Option<SystemTime>,
    /// GitHub's state: success, failure, error, in_progress, queued, pending, inactive.
    pub state: String,
    /// The deployed site, else the deployment's log.
    pub url: Option<String>,
}

/// What the panel shows for one repository.
#[derive(Debug, Clone, PartialEq)]
pub struct RepoActions {
    pub repo: GitHubRepo,
    pub runs: Vec<Run>,
    pub deployments: Vec<Deployment>,
    pub error: Option<String>,
    pub fetched_at: Option<SystemTime>,
    /// Found by listing the token's repositories, not open in a pane or configured.
    pub discovered: bool,
}

impl RepoActions {
    pub fn slug(&self) -> String {
        format!("{}/{}", self.repo.owner, self.repo.repo)
    }
}

#[derive(Default)]
struct State {
    repos: Vec<GitHubRepo>,
    /// List the token's repositories too.
    discover: bool,
    /// What that listing found, minus `repos`.
    discovered: Vec<GitHubRepo>,
    /// Why listing failed.
    discover_error: Option<String>,
    active: bool,
    data: Vec<RepoActions>,
    busy: bool,
    /// The outcome of the last re-run or cancel.
    note: Option<String>,
}

impl State {
    /// Every repository to poll, in the order the panel shows them.
    fn order(&self) -> Vec<GitHubRepo> {
        let mut out = self.repos.clone();
        if self.discover {
            out.extend(self.discovered.iter().filter(|r| !self.repos.contains(r)).cloned());
        }
        out
    }

    fn reorder(&mut self) {
        let order = self.order();
        self.data.retain(|d| order.contains(&d.repo));
        self.data.sort_by_key(|d| order.iter().position(|r| *r == d.repo));
        for d in &mut self.data {
            d.discovered = !self.repos.contains(&d.repo);
        }
    }
}

enum Msg {
    Refresh,
    Rerun { repo: GitHubRepo, id: u64, failed_only: bool },
    Cancel { repo: GitHubRepo, id: u64 },
}

pub struct ActionsWatcher {
    state: Arc<Mutex<State>>,
    tx: Sender<Msg>,
}

/// What [`ActionsWatcher::get`] returns.
pub struct Snapshot {
    pub repos: Vec<RepoActions>,
    pub busy: bool,
    pub note: Option<String>,
    /// Listing the token's repositories is on.
    pub discover: bool,
    /// Why listing them failed.
    pub discover_error: Option<String>,
}

impl ActionsWatcher {
    pub fn new(on_update: impl Fn() + Send + 'static) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let (tx, rx) = channel();
        let shared = state.clone();
        std::thread::Builder::new().name("github-actions".into()).spawn(move || poll(&shared, &rx, on_update)).ok();
        Self { state, tx }
    }

    /// The repositories to watch, most relevant first.
    pub fn set_repos(&self, repos: Vec<GitHubRepo>) {
        let Ok(mut s) = self.state.lock() else { return };
        if s.repos != repos {
            s.repos = repos;
            s.reorder();
            if s.active {
                let _ = self.tx.send(Msg::Refresh);
            }
        }
    }

    /// Also show the token's recently pushed repositories that use Actions.
    pub fn set_discover(&self, discover: bool) {
        let Ok(mut s) = self.state.lock() else { return };
        if s.discover != discover {
            s.discover = discover;
            s.reorder();
            if s.active {
                let _ = self.tx.send(Msg::Refresh);
            }
        }
    }

    /// Poll only while the panel shows.
    pub fn set_active(&self, active: bool) {
        let Ok(mut s) = self.state.lock() else { return };
        if s.active != active {
            s.active = active;
            if active {
                let _ = self.tx.send(Msg::Refresh);
            }
        }
    }

    pub fn refresh(&self) {
        let _ = self.tx.send(Msg::Refresh);
    }

    pub fn rerun(&self, repo: GitHubRepo, id: u64, failed_only: bool) {
        let _ = self.tx.send(Msg::Rerun { repo, id, failed_only });
    }

    pub fn cancel(&self, repo: GitHubRepo, id: u64) {
        let _ = self.tx.send(Msg::Cancel { repo, id });
    }

    pub fn get(&self) -> Snapshot {
        match self.state.lock() {
            Ok(s) => Snapshot {
                repos: s.data.clone(),
                busy: s.busy,
                note: s.note.clone(),
                discover: s.discover,
                discover_error: s.discover_error.clone().filter(|_| s.discover),
            },
            Err(_) => Snapshot { repos: Vec::new(), busy: false, note: None, discover: false, discover_error: None },
        }
    }
}

fn poll(state: &Mutex<State>, rx: &Receiver<Msg>, notify: impl Fn()) {
    let mut client = GitHubClient::new();
    let mut settled: HashMap<u64, (String, Option<String>)> = HashMap::new();
    let mut wait = QUIET_EVERY;
    let mut discovered_at: Option<Instant> = None;
    loop {
        let msg = match rx.recv_timeout(wait) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        match msg {
            Some(Msg::Rerun { repo, id, failed_only }) => {
                let path = format!("/repos/{}/{}/actions/runs/{id}/{}", repo.owner, repo.repo, if failed_only { "rerun-failed-jobs" } else { "rerun" });
                note(state, client.post(&path).map(|_| "Re-run started".to_string()), &notify);
                std::thread::sleep(Duration::from_secs(2));
            }
            Some(Msg::Cancel { repo, id }) => {
                let path = format!("/repos/{}/{}/actions/runs/{id}/cancel", repo.owner, repo.repo);
                note(state, client.post(&path).map(|_| "Cancelling the run".to_string()), &notify);
                std::thread::sleep(Duration::from_secs(2));
            }
            Some(Msg::Refresh) | None => {}
        }
        let discover = match state.lock() {
            Ok(s) if s.active => s.discover,
            _ => {
                wait = Duration::from_secs(3600);
                continue;
            }
        };
        if let Ok(mut s) = state.lock() {
            s.busy = true;
        }
        notify();
        if discover && discovered_at.is_none_or(|at| at.elapsed() >= DISCOVER_EVERY) {
            let found = discover_repos(&mut client);
            if let Ok(mut s) = state.lock() {
                match found {
                    Ok(repos) => {
                        s.discovered = repos;
                        s.discover_error = None;
                        discovered_at = Some(Instant::now());
                    }
                    // Try again next round, keeping what we had.
                    Err(e) => s.discover_error = Some(e),
                }
                s.reorder();
            }
        }
        let repos = match state.lock() {
            Ok(s) => s.order(),
            Err(_) => return,
        };
        let mut any_active = false;
        for repo in repos {
            let mut fetched = fetch(&mut client, &repo, &mut settled);
            any_active |= fetched.runs.iter().any(|r| r.state.active()) || fetched.deployments.iter().any(|d| !settles(&d.state));
            if let Ok(mut s) = state.lock() {
                let order = s.order();
                fetched.discovered = !s.repos.contains(&repo);
                match s.data.iter_mut().find(|d| d.repo == repo) {
                    // Keep showing what we had when a refresh fails.
                    Some(d) if fetched.error.is_some() => d.error = fetched.error,
                    Some(d) => *d = fetched,
                    None if order.contains(&repo) => s.data.push(fetched),
                    None => {}
                }
                s.data.sort_by_key(|d| order.iter().position(|r| *r == d.repo));
            }
            notify();
        }
        if let Ok(mut s) = state.lock() {
            s.busy = false;
        }
        notify();
        wait = if any_active { BUSY_EVERY } else { QUIET_EVERY };
    }
}

fn note(state: &Mutex<State>, result: Result<String, crate::github::ApiError>, notify: &impl Fn()) {
    if let Ok(mut s) = state.lock() {
        s.note = Some(result.unwrap_or_else(|e| e.to_string()));
    }
    notify();
}

/// Deployment states that never change again.
fn settles(state: &str) -> bool {
    matches!(state, "success" | "failure" | "error" | "inactive")
}

/// The token's repositories pushed to within [`DISCOVER_WITHIN`], newest first.
fn discover_repos(client: &mut GitHubClient) -> Result<Vec<GitHubRepo>, String> {
    if !client.has_token() {
        return Err("Set GITHUB_TOKEN or run `gh auth login` to list all your repositories".into());
    }
    let page: Vec<RawRepo> = client
        .get("/user/repos?sort=pushed&direction=desc&per_page=50&affiliation=owner,collaborator,organization_member")
        .map_err(|e| e.to_string())?;
    Ok(recent(page, SystemTime::now()))
}

fn recent(page: Vec<RawRepo>, now: SystemTime) -> Vec<GitHubRepo> {
    page.into_iter()
        .filter(|r| !r.archived && !r.disabled)
        .filter(|r| r.pushed_at.as_deref().and_then(parse_time).and_then(|t| now.duration_since(t).ok()).is_some_and(|age| age <= DISCOVER_WITHIN))
        .take(DISCOVER_MAX)
        .map(|r| GitHubRepo { owner: r.owner.login, repo: r.name })
        .collect()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawRepo {
    name: String,
    owner: Login,
    archived: bool,
    disabled: bool,
    pushed_at: Option<String>,
}

fn fetch(client: &mut GitHubClient, repo: &GitHubRepo, settled: &mut HashMap<u64, (String, Option<String>)>) -> RepoActions {
    let base = format!("/repos/{}/{}", repo.owner, repo.repo);
    let mut out = RepoActions { repo: repo.clone(), runs: Vec::new(), deployments: Vec::new(), error: None, fetched_at: Some(SystemTime::now()), discovered: false };
    match client.get::<RunsPage>(&format!("{base}/actions/runs?per_page={RUNS}")) {
        Ok(page) => out.runs = page.workflow_runs.into_iter().map(Run::from).collect(),
        Err(e) => {
            out.error = Some(e.to_string());
            return out;
        }
    }
    // What each running job is doing.
    for run in out.runs.iter_mut().filter(|r| r.state == RunState::Running).take(3) {
        if let Ok(jobs) = client.get::<JobsPage>(&format!("{base}/actions/runs/{}/jobs?filter=latest&per_page=20", run.id)) {
            run.jobs = jobs.jobs.into_iter().map(Job::from).collect();
        }
    }
    if let Ok(deps) = client.get::<Vec<RawDeployment>>(&format!("{base}/deployments?per_page={DEPLOYMENTS}")) {
        for d in deps {
            let (state, url) = match settled.get(&d.id) {
                Some(known) => known.clone(),
                None => {
                    let latest = client.get::<Vec<RawStatus>>(&format!("{base}/deployments/{}/statuses?per_page=1", d.id)).ok().and_then(|v| v.into_iter().next());
                    let state = latest.as_ref().map_or_else(|| "pending".to_string(), |s| s.state.clone());
                    let url = latest.and_then(|s| s.environment_url.filter(|u| !u.is_empty()).or(s.log_url.filter(|u| !u.is_empty())));
                    if settles(&state) {
                        settled.insert(d.id, (state.clone(), url.clone()));
                    }
                    (state, url)
                }
            };
            out.deployments.push(Deployment {
                id: d.id,
                environment: d.environment,
                reference: d.reference,
                sha: d.sha.chars().take(7).collect(),
                creator: d.creator.map(|c| c.login).unwrap_or_default(),
                created_at: parse_time(&d.created_at),
                state,
                url,
            });
        }
    }
    out
}

#[derive(Deserialize)]
struct RunsPage {
    #[serde(default)]
    workflow_runs: Vec<RawRun>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawRun {
    id: u64,
    name: Option<String>,
    display_title: String,
    head_branch: Option<String>,
    event: String,
    status: Option<String>,
    conclusion: Option<String>,
    html_url: String,
    run_number: u64,
    run_started_at: Option<String>,
    updated_at: Option<String>,
    actor: Option<Login>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Login {
    login: String,
}

impl From<RawRun> for Run {
    fn from(r: RawRun) -> Self {
        Run {
            id: r.id,
            workflow: r.name.unwrap_or_else(|| "workflow".into()),
            title: r.display_title.lines().next().unwrap_or_default().to_string(),
            branch: r.head_branch.unwrap_or_default(),
            event: r.event,
            actor: r.actor.map(|a| a.login).unwrap_or_default(),
            number: r.run_number,
            state: RunState::from(r.status.as_deref().unwrap_or(""), r.conclusion.as_deref()),
            url: r.html_url,
            started_at: r.run_started_at.as_deref().and_then(parse_time),
            updated_at: r.updated_at.as_deref().and_then(parse_time),
            jobs: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
struct JobsPage {
    #[serde(default)]
    jobs: Vec<RawJob>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawJob {
    name: String,
    status: String,
    conclusion: Option<String>,
    steps: Vec<RawStep>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawStep {
    name: String,
    status: String,
    conclusion: Option<String>,
}

impl From<RawJob> for Job {
    fn from(j: RawJob) -> Self {
        let state = RunState::from(&j.status, j.conclusion.as_deref());
        let step = j
            .steps
            .iter()
            .find(|s| s.status == "in_progress")
            .or_else(|| j.steps.iter().find(|s| s.conclusion.as_deref() == Some("failure")))
            .map(|s| s.name.clone());
        Job { name: j.name, state, step, steps_done: j.steps.iter().filter(|s| s.status == "completed").count(), steps: j.steps.len() }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawDeployment {
    id: u64,
    #[serde(rename = "ref")]
    reference: String,
    sha: String,
    environment: String,
    created_at: String,
    creator: Option<Login>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawStatus {
    state: String,
    environment_url: Option<String>,
    log_url: Option<String>,
}

/// GitHub's timestamps: `2026-12-07T15:04:05Z`.
pub fn parse_time(s: &str) -> Option<SystemTime> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[10] != b'T' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (hh, mm, ss) = (n(11..13)?, n(14..16)?, n(17..19)?);
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hh * 3600 + mm * 60 + ss;
    u64::try_from(secs).ok().map(|s| UNIX_EPOCH + Duration::from_secs(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Against the real API: cargo test -p nterm-git live_actions -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_actions() {
        let mut client = GitHubClient::new();
        let repo = GitHubRepo { owner: "vele".into(), repo: "nterm".into() };
        let got = fetch(&mut client, &repo, &mut HashMap::new());
        assert_eq!(got.error, None);
        for r in &got.runs {
            println!("{:?} {} #{} {} {} {:?}", r.state, r.workflow, r.number, r.branch, r.title, r.started_at.map(|t| t.elapsed().unwrap_or_default()));
        }
        println!("{} deployments", got.deployments.len());
        assert!(!got.runs.is_empty());
    }

    /// cargo test -p nterm-git live_discover -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_discover() {
        let mut client = GitHubClient::new();
        let repos = discover_repos(&mut client).unwrap();
        let mut settled = HashMap::new();
        for repo in &repos {
            let got = fetch(&mut client, repo, &mut settled);
            println!("{}/{}: {} runs, {} deployments, {:?}", repo.owner, repo.repo, got.runs.len(), got.deployments.len(), got.error);
        }
        // Again: unchanged lists come back from the ETag cache.
        let t = std::time::Instant::now();
        for repo in &repos {
            assert_eq!(fetch(&mut client, repo, &mut settled).error, None);
        }
        println!("second pass {:?}", t.elapsed());
    }

    #[test]
    fn recent_repos() {
        let page: Vec<RawRepo> = serde_json::from_str(
            r#"[{"name":"a","owner":{"login":"o"},"archived":false,"pushed_at":"2026-12-07T10:00:00Z"},
            {"name":"old","owner":{"login":"o"},"archived":false,"pushed_at":"2026-01-01T00:00:00Z"},
            {"name":"gone","owner":{"login":"o"},"archived":true,"pushed_at":"2026-12-07T10:00:00Z"},
            {"name":"b","owner":{"login":"org"},"pushed_at":"2026-12-01T10:00:00Z"}]"#,
        )
        .unwrap();
        let now = parse_time("2026-12-07T12:00:00Z").unwrap();
        let got: Vec<String> = recent(page, now).into_iter().map(|r| format!("{}/{}", r.owner, r.repo)).collect();
        assert_eq!(got, ["o/a", "org/b"]);
    }

    #[test]
    fn times() {
        let t = parse_time("2026-12-07T15:04:05Z").unwrap();
        assert_eq!(t.duration_since(UNIX_EPOCH).unwrap().as_secs(), 1_796_655_845);
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(UNIX_EPOCH));
        assert_eq!(parse_time("nope"), None);
    }

    #[test]
    fn runs_and_jobs() {
        let page: RunsPage = serde_json::from_str(
            r#"{"workflow_runs":[{"id":7,"name":"CI","display_title":"0.9.3: git panel\n\nbody","head_branch":"main","event":"push",
            "status":"in_progress","conclusion":null,"html_url":"https://github.com/o/r/actions/runs/7","run_number":42,
            "run_started_at":"2026-12-07T15:00:00Z","updated_at":"2026-12-07T15:01:00Z","actor":{"login":"vele"}},
            {"id":6,"name":"CI","display_title":"x","head_branch":"main","event":"push","status":"completed","conclusion":"timed_out","html_url":"u","run_number":41}]}"#,
        )
        .unwrap();
        let runs: Vec<Run> = page.workflow_runs.into_iter().map(Run::from).collect();
        assert_eq!(runs[0].title, "0.9.3: git panel");
        assert_eq!(runs[0].state, RunState::Running);
        assert_eq!(runs[0].actor, "vele");
        assert_eq!(runs[1].state, RunState::Failure);
        let jobs: JobsPage = serde_json::from_str(
            r#"{"jobs":[{"name":"build","status":"in_progress","conclusion":null,"steps":[
            {"name":"checkout","status":"completed","conclusion":"success"},{"name":"cargo build","status":"in_progress","conclusion":null},
            {"name":"upload","status":"queued","conclusion":null}]}]}"#,
        )
        .unwrap();
        let job = Job::from(jobs.jobs.into_iter().next().unwrap());
        assert_eq!((job.step.as_deref(), job.steps_done, job.steps), (Some("cargo build"), 1, 3));
    }
}
