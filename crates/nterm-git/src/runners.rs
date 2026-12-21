//! Self-hosted GitHub Actions runners, grouped by the machine they run on, for
//! the Runners side panel.
//!
//! [`RunnersWatcher`] lists the runners of every organization the token can
//! manage, on one background thread: every 30 seconds while the panel shows,
//! every minute otherwise (or not at all with `background` off). GitHub keeps
//! no per-runner history that's cheap to read (an organization can start
//! thousands of runs a day, each needing its own call to see which runner it
//! used), so busy time is counted from these samples instead: a runner busy at
//! two samples in a row was busy in between, one busy at only one of them
//! counts half. The day's totals are saved to a file so a restart keeps them.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::github::{ApiError, GitHubClient};

const ACTIVE_EVERY: Duration = Duration::from_secs(30);
const BACKGROUND_EVERY: Duration = Duration::from_secs(60);
/// How often to list the token's organizations again.
const ORGS_EVERY: Duration = Duration::from_secs(30 * 60);
/// How often to look for a login that works, by itself, after GitHub refused the
/// one there is: while the panel shows, or once if the login worked until then (each
/// look starts `gh`, and WSL with it). A click on refresh looks right away.
const LOGIN_EVERY: Duration = Duration::from_secs(5 * 60);
/// A gap between samples longer than this (asleep, offline) isn't counted.
const MAX_GAP: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, PartialEq)]
pub struct Runner {
    pub org: String,
    pub id: u64,
    pub name: String,
    pub online: bool,
    pub busy: bool,
    pub labels: Vec<String>,
    /// When it went busy, if nterm saw it happen (else it was busy at the first sample).
    pub busy_since: Option<SystemTime>,
    /// Busy time today, as sampled.
    pub busy_today: Duration,
}

impl Runner {
    /// Its page in the organization's settings.
    pub fn url(&self) -> String {
        format!("https://github.com/organizations/{}/settings/actions/runners/{}", self.org, self.id)
    }
}

/// The runners on one machine.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Host {
    pub name: String,
    /// Busy first (longest busy first), then idle, then offline.
    pub runners: Vec<Runner>,
    /// The most runners busy at once in each of the last [`SERIES_SLOTS`] ten
    /// minutes, oldest first; `None` where nterm wasn't watching.
    pub series: Vec<Option<u16>>,
}

impl Host {
    pub fn busy(&self) -> usize {
        self.runners.iter().filter(|r| r.busy).count()
    }

    pub fn offline(&self) -> usize {
        self.runners.iter().filter(|r| !r.online).count()
    }

    pub fn busy_today(&self) -> Duration {
        self.runners.iter().map(|r| r.busy_today).sum()
    }
}

/// What [`RunnersWatcher::get`] returns.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// Busiest first.
    pub hosts: Vec<Host>,
    /// Organizations whose runners are listed.
    pub orgs: Vec<String>,
    /// Organizations whose runners the token can't see (needs org admin).
    pub no_access: Vec<String>,
    /// What went wrong last time; `hosts` are then the last ones known.
    pub error: Option<String>,
    /// When everything was last read without trouble.
    pub checked: Option<SystemTime>,
    /// Busy time is counted from here (today's first sample).
    pub counting_since: Option<SystemTime>,
    /// A fetch is under way.
    pub loading: bool,
    /// [`Host::series`] for all hosts together.
    pub series: Vec<Option<u16>>,
}

/// The local day: a key that changes at midnight, and when it started.
pub type Today = Box<dyn Fn() -> (String, SystemTime) + Send>;

#[derive(Default)]
struct State {
    active: bool,
    background: bool,
    snap: Snapshot,
}

/// Why to poll now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wake {
    /// The panel opened, or a setting changed.
    Changed,
    /// Someone clicked refresh: check the login and the organizations again too.
    Clicked,
}

pub struct RunnersWatcher {
    state: Arc<Mutex<State>>,
    tx: Sender<Wake>,
}

impl RunnersWatcher {
    /// `save` keeps the day's busy time across restarts; `today` says what day it is.
    pub fn new(save: Option<PathBuf>, today: Today, on_update: impl Fn() + Send + 'static) -> Self {
        Self::start(Poller::new(GitHubClient::new(), save, today), on_update)
    }

    fn start(poller: Poller, on_update: impl Fn() + Send + 'static) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let (tx, rx) = channel();
        let shared = state.clone();
        std::thread::Builder::new().name("github-runners".into()).spawn(move || poll(&shared, &rx, poller, on_update)).ok();
        Self { state, tx }
    }

    /// Poll faster while the panel shows.
    pub fn set_active(&self, active: bool) {
        let Ok(mut s) = self.state.lock() else { return };
        if s.active != active {
            s.active = active;
            if active {
                let _ = self.tx.send(Wake::Changed);
            }
        }
    }

    /// Keep sampling while the panel is closed, so busy time covers the whole day.
    pub fn set_background(&self, on: bool) {
        let Ok(mut s) = self.state.lock() else { return };
        if s.background != on {
            s.background = on;
            let _ = self.tx.send(Wake::Changed);
        }
    }

    pub fn refresh(&self) {
        let _ = self.tx.send(Wake::Clicked);
    }

    pub fn get(&self) -> Snapshot {
        self.state.lock().map(|s| s.snap.clone()).unwrap_or_default()
    }
}

/// Busy time saved for the day.
#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
struct Saved {
    day: String,
    /// Unix seconds of the day's first sample.
    since: u64,
    /// "org/runner" → busy seconds.
    busy: HashMap<String, f64>,
    /// Host (or [`ALL_HOSTS`]) → ten-minute slot → most runners busy at once.
    /// Kept across midnight, for a day.
    #[serde(default)]
    series: HashMap<String, BTreeMap<u64, u16>>,
}

/// The [`Saved::series`] key for all hosts together.
const ALL_HOSTS: &str = "*";
/// Seconds per sparkline slot.
const SLOT_SECS: u64 = 600;
/// Slots in [`Host::series`]: six hours.
pub const SERIES_SLOTS: usize = 36;
/// Slots kept: a day.
const SLOTS_KEPT: u64 = 144;

/// Note how many runners are busy on each host now.
fn record(series: &mut HashMap<String, BTreeMap<u64, u16>>, runners: &[Runner], now: SystemTime) {
    let slot = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) / SLOT_SECS;
    let mut busy: HashMap<String, u16> = HashMap::new();
    for r in runners {
        *busy.entry(host_of(&r.name)).or_default() += u16::from(r.busy);
    }
    let total = busy.values().sum();
    busy.insert(ALL_HOSTS.into(), total);
    for (host, n) in busy {
        let peak = series.entry(host).or_default().entry(slot).or_default();
        *peak = (*peak).max(n);
    }
    let oldest = slot.saturating_sub(SLOTS_KEPT);
    series.retain(|_, slots| {
        slots.retain(|&s, _| s > oldest);
        !slots.is_empty()
    });
}

/// The last [`SERIES_SLOTS`] slots of a host's series, oldest first.
fn recent(series: &HashMap<String, BTreeMap<u64, u16>>, host: &str, now: SystemTime) -> Vec<Option<u16>> {
    let slot = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) / SLOT_SECS;
    let slots = series.get(host);
    (0..SERIES_SLOTS as u64).rev().map(|back| slots.and_then(|s| s.get(&slot.saturating_sub(back)).copied())).collect()
}

fn poll(state: &Mutex<State>, rx: &Receiver<Wake>, mut poller: Poller, notify: impl Fn()) {
    let mut wait = Duration::ZERO;
    loop {
        let mut clicked = match rx.recv_timeout(wait) {
            Ok(wake) => wake == Wake::Clicked,
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        clicked |= rx.try_iter().any(|wake| wake == Wake::Clicked);
        let (active, background) = match state.lock() {
            Ok(s) => (s.active, s.background),
            Err(_) => return,
        };
        if !active && !background {
            wait = Duration::from_secs(3600);
            continue;
        }
        wait = if active { ACTIVE_EVERY } else { BACKGROUND_EVERY };
        set(state, &notify, |s| s.snap.loading = true);
        let snap = poller.round(active, clicked, Instant::now(), SystemTime::now());
        set(state, &notify, |s| s.snap = snap);
    }
}

/// How asking GitHub went.
#[derive(Default)]
struct Asked {
    error: Option<String>,
    /// GitHub no longer takes the token (401).
    rejected: bool,
    /// The organizations whose runners were listed.
    answered: Vec<String>,
    /// GitHub said something, if only no.
    reached: bool,
}

/// What the watcher's thread knows, from one poll to the next.
struct Poller {
    client: GitHubClient,
    save: Option<PathBuf>,
    today: Today,
    saved: Saved,
    orgs: Vec<String>,
    orgs_at: Option<Instant>,
    no_access: Vec<String>,
    /// Organizations without runners, skipped until the organizations are listed again.
    empty: Vec<String>,
    /// Each organization's runners when they were last listed. A failed call leaves
    /// them, so the panel doesn't go empty over one timeout.
    lists: HashMap<String, Vec<Runner>>,
    /// Each organization's last sample: when, and which runners ("org/name") were busy.
    last: HashMap<String, (SystemTime, HashMap<String, bool>)>,
    busy_since: HashMap<String, Option<SystemTime>>,
    /// When it last looked for a login that works.
    login_at: Option<Instant>,
    /// The login has listed runners since.
    worked: bool,
    checked: Option<SystemTime>,
}

impl Poller {
    fn new(client: GitHubClient, save: Option<PathBuf>, today: Today) -> Self {
        let saved = save.as_ref().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice::<Saved>(&b).ok()).unwrap_or_default();
        Self {
            client,
            save,
            today,
            saved,
            orgs: Vec::new(),
            orgs_at: None,
            no_access: Vec::new(),
            empty: Vec::new(),
            lists: HashMap::new(),
            last: HashMap::new(),
            busy_since: HashMap::new(),
            login_at: None,
            worked: false,
            checked: None,
        }
    }

    /// Refused by every organization: the token most likely lacks the admin:org scope.
    fn all_denied(&self) -> bool {
        !self.orgs.is_empty() && self.orgs.iter().all(|o| self.no_access.contains(o))
    }

    fn looked(&mut self, now: Instant) {
        self.login_at = Some(now);
        self.worked = false;
    }

    /// Ask every organization again, also those that said no or had no runners.
    fn start_over(&mut self) {
        self.no_access.clear();
        self.empty.clear();
        self.orgs_at = None;
    }

    /// Ask GitHub once, and say what to show. `active`: the panel shows. `now` and `at`
    /// are the same moment.
    fn round(&mut self, active: bool, clicked: bool, now: Instant, at: SystemTime) -> Snapshot {
        let asked = self.ask(active, clicked, now);
        self.worked |= !asked.answered.is_empty();
        self.count(&asked.answered, at);
        if asked.error.is_none() && asked.reached {
            self.checked = Some(at);
        }
        let error = if self.all_denied() {
            Some("Your GitHub login can't list runners. Run `gh auth refresh -h github.com -s admin:org`".into())
        } else {
            asked.error
        };
        self.snapshot(error, at)
    }

    /// List the runners, looking for another login if this one is refused: the token
    /// may have been replaced since, and on Windows, WSL's gh login may have the access
    /// this one lacks.
    fn ask(&mut self, active: bool, clicked: bool, now: Instant) -> Asked {
        let look = clicked || self.login_at.is_none_or(|t| (active || self.worked) && now.saturating_duration_since(t) >= LOGIN_EVERY);
        if look && self.all_denied() {
            self.looked(now);
            self.client.forget_token();
            self.start_over();
        } else if clicked {
            self.client.renew_token();
            self.start_over();
        }
        if !self.client.has_token() {
            return Asked { error: Some("Set GITHUB_TOKEN or run `gh auth login` to see your runners".into()), ..Asked::default() };
        }
        let mut asked = self.list(now);
        if !look {
            return asked;
        }
        if asked.rejected {
            // The client looks its token up again after a 401.
            self.looked(now);
            self.start_over();
            asked = self.list(now);
        }
        if self.all_denied() {
            self.looked(now);
            if self.client.use_wsl_token() {
                log::info!("runners: the GitHub token was refused by every organization; trying WSL's gh login");
                self.start_over();
                asked = self.list(now);
            }
        }
        if asked.error.is_some() && !asked.rejected {
            // Never got an answer: look again as soon as GitHub gives one.
            self.login_at = None;
        }
        asked
    }

    /// One call for each organization that may have runners to show.
    fn list(&mut self, now: Instant) -> Asked {
        let mut asked = Asked::default();
        if self.orgs_at.is_none_or(|t| now.saturating_duration_since(t) >= ORGS_EVERY) {
            match self.client.get::<Vec<Org>>("/user/orgs?per_page=100") {
                Ok(list) => {
                    self.start_over();
                    self.orgs = list.into_iter().map(|o| o.login).collect();
                    self.orgs_at = Some(now);
                    self.lists.retain(|org, _| self.orgs.contains(org));
                    asked.reached = true;
                }
                Err(e) if self.orgs.is_empty() || e == ApiError::Unauthorized => {
                    return Asked { error: Some(e.to_string()), rejected: e == ApiError::Unauthorized, ..asked };
                }
                Err(_) => {}
            }
        }
        let visible: Vec<String> = self.orgs.iter().filter(|o| !self.no_access.contains(o) && !self.empty.contains(o)).cloned().collect();
        for org in visible {
            match org_runners(&mut self.client, &org) {
                Ok(rs) => {
                    asked.reached = true;
                    if rs.is_empty() {
                        self.empty.push(org.clone());
                    }
                    self.lists.insert(org.clone(), rs);
                    asked.answered.push(org);
                }
                Err(ApiError::Forbidden(_) | ApiError::NotFound { .. }) => {
                    asked.reached = true;
                    self.lists.remove(&org);
                    self.no_access.push(org);
                }
                Err(e) => {
                    asked.error = Some(e.to_string());
                    if e == ApiError::Unauthorized {
                        asked.rejected = true;
                        break;
                    }
                }
            }
        }
        asked
    }

    /// Count busy time from the samples of the organizations that `answered`. The
    /// others' last lists are old: they show, but say nothing about now.
    fn count(&mut self, answered: &[String], at: SystemTime) {
        let mut sampled = Vec::new();
        for org in answered {
            let Some(runners) = self.lists.get(org) else { continue };
            let busy_now: HashMap<String, bool> = runners.iter().map(|r| (key(r), r.busy)).collect();
            account(&mut self.saved.busy, &mut self.busy_since, self.last.get(org), &busy_now, at);
            self.last.insert(org.clone(), (at, busy_now));
            sampled.extend(runners.iter().cloned());
        }
        // A new day starts the count again; the sparklines carry on.
        let (day, _) = (self.today)();
        if self.saved.day != day {
            self.saved = Saved { day, series: std::mem::take(&mut self.saved.series), ..Saved::default() };
        }
        if answered.is_empty() {
            return;
        }
        if self.saved.since == 0 {
            self.saved.since = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        }
        if !sampled.is_empty() {
            record(&mut self.saved.series, &sampled, at);
        }
        if let Some(path) = &self.save
            && let Err(e) = write_whole(path, &self.saved)
        {
            log::warn!("could not save {}: {e}", path.display());
        }
    }

    fn snapshot(&self, error: Option<String>, at: SystemTime) -> Snapshot {
        let mut runners = Vec::new();
        for org in self.orgs.iter().filter_map(|o| self.lists.get(o)) {
            for r in org {
                let k = key(r);
                // Too long ago to say it has been busy all along.
                let fresh = self.last.get(&r.org).is_some_and(|(t, _)| !too_long(*t, at));
                runners.push(Runner {
                    busy_since: self.busy_since.get(&k).copied().flatten().filter(|_| fresh),
                    busy_today: Duration::from_secs_f64(self.saved.busy.get(&k).copied().unwrap_or(0.0)),
                    ..r.clone()
                });
            }
        }
        let mut hosts = group(runners);
        for h in &mut hosts {
            h.series = recent(&self.saved.series, &h.name, at);
        }
        Snapshot {
            hosts,
            orgs: self.orgs.iter().filter(|o| !self.no_access.contains(o)).cloned().collect(),
            no_access: self.no_access.clone(),
            error,
            checked: self.checked,
            counting_since: (self.saved.since > 0).then(|| UNIX_EPOCH + Duration::from_secs(self.saved.since)),
            loading: false,
            series: recent(&self.saved.series, ALL_HOSTS, at),
        }
    }
}

/// Write then rename, so a crash mid-write, or another nterm reading the file just
/// then, never finds half of it (which would start the day's count again).
fn write_whole(path: &Path, saved: &Saved) -> std::io::Result<()> {
    let json = serde_json::to_vec(saved)?;
    // Every window writes this file, so each needs a name of its own to write to.
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Whether nterm wasn't watching between these samples (asleep, offline).
fn too_long(before: SystemTime, now: SystemTime) -> bool {
    now.duration_since(before).unwrap_or_default() > MAX_GAP
}

/// Add the time since the last sample to each runner's busy total (all of it if
/// busy at both samples, half if at one), and note when runners went busy. After a
/// gap of more than [`MAX_GAP`] it's as if they were seen for the first time.
fn account(total: &mut HashMap<String, f64>, busy_since: &mut HashMap<String, Option<SystemTime>>, last: Option<&(SystemTime, HashMap<String, bool>)>, busy_now: &HashMap<String, bool>, now: SystemTime) {
    let last = last.filter(|(at, _)| !too_long(*at, now));
    if let Some((at, before)) = last {
        let gap = now.duration_since(*at).unwrap_or_default();
        for (k, busy) in busy_now {
            let share = match (before.get(k).copied().unwrap_or(false), *busy) {
                (true, true) => 1.0,
                (true, false) | (false, true) => 0.5,
                (false, false) => 0.0,
            };
            if share > 0.0 {
                *total.entry(k.clone()).or_default() += gap.as_secs_f64() * share;
            }
        }
    } else {
        // Whatever was running then may have finished, and something else started.
        busy_since.retain(|k, _| !busy_now.contains_key(k));
    }
    for (k, busy) in busy_now {
        match (last.and_then(|(_, b)| b.get(k).copied()), *busy) {
            (_, false) => {
                busy_since.remove(k);
            }
            // Went busy between the samples: call it halfway.
            (Some(false), true) => {
                let at = last.map_or(now, |(t, _)| *t + now.duration_since(*t).unwrap_or_default() / 2);
                busy_since.insert(k.clone(), Some(at));
            }
            // Busy when first seen: since when isn't known.
            (None, true) => {
                busy_since.entry(k.clone()).or_insert(None);
            }
            (Some(true), true) => {}
        }
    }
}

fn set(state: &Mutex<State>, notify: &impl Fn(), f: impl FnOnce(&mut State)) {
    if let Ok(mut s) = state.lock() {
        f(&mut s);
    }
    notify();
}

fn key(r: &Runner) -> String {
    format!("{}/{}", r.org, r.name)
}

fn org_runners(client: &mut GitHubClient, org: &str) -> Result<Vec<Runner>, ApiError> {
    let mut out = Vec::new();
    for page in 1..=10 {
        let got: RunnersPage = client.get(&format!("/orgs/{org}/actions/runners?per_page=100&page={page}"))?;
        let n = got.runners.len();
        out.extend(got.runners.into_iter().map(|r| Runner {
            org: org.to_string(),
            id: r.id,
            name: r.name,
            online: r.status == "online",
            busy: r.busy,
            labels: r.labels.into_iter().map(|l| l.name).filter(|l| !matches!(l.as_str(), "self-hosted" | "Linux" | "X64" | "Windows" | "macOS" | "ARM64")).collect(),
            busy_since: None,
            busy_today: Duration::ZERO,
        }));
        if n < 100 || out.len() >= got.total_count {
            break;
        }
    }
    Ok(out)
}

/// The machine a runner is on, from its name: a `runN` part (`run1-01`,
/// `a32-run3-4`, `go-order-deploy-run1`), else the name without a trailing
/// instance number (`github-runner-0003-2` → `github-runner-0003`).
pub fn host_of(name: &str) -> String {
    let is_run = |t: &str| t.len() > 3 && t.starts_with("run") && t[3..].bytes().all(|b| b.is_ascii_digit());
    if let Some(t) = name.split('-').find(|t| is_run(t)) {
        return t.to_string();
    }
    match name.rsplit_once('-') {
        Some((head, n)) if !head.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => head.to_string(),
        _ => name.to_string(),
    }
}

fn group(runners: Vec<Runner>) -> Vec<Host> {
    let mut hosts: Vec<Host> = Vec::new();
    for r in runners {
        let name = host_of(&r.name);
        match hosts.iter_mut().find(|h| h.name == name) {
            Some(h) => h.runners.push(r),
            None => hosts.push(Host { name, runners: vec![r], ..Host::default() }),
        }
    }
    for h in &mut hosts {
        h.runners.sort_by(|a, b| {
            let rank = |r: &Runner| if r.busy { 0 } else if r.online { 1 } else { 2 };
            rank(a).cmp(&rank(b)).then(a.busy_since.cmp(&b.busy_since)).then_with(|| a.name.cmp(&b.name))
        });
    }
    hosts.sort_by(|a, b| b.busy().cmp(&a.busy()).then(b.busy_today().cmp(&a.busy_today())).then_with(|| a.name.cmp(&b.name)));
    hosts
}

#[derive(Deserialize)]
struct Org {
    login: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RunnersPage {
    total_count: usize,
    runners: Vec<RawRunner>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawRunner {
    id: u64,
    name: String,
    status: String,
    busy: bool,
    labels: Vec<Label>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Label {
    name: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::Login;

    #[test]
    fn hosts_from_runner_names() {
        assert_eq!(host_of("run1-01"), "run1");
        assert_eq!(host_of("run3-poker-ci-1-d405113b55e2"), "run3");
        assert_eq!(host_of("a32-run3-4"), "run3");
        assert_eq!(host_of("go-order-deploy-run1"), "run1");
        assert_eq!(host_of("github-runner-0003-2"), "github-runner-0003");
        assert_eq!(host_of("android-pay-release-1"), "android-pay-release");
        assert_eq!(host_of("builder"), "builder");
        assert_eq!(host_of("runner-x"), "runner-x");
    }

    fn runner(name: &str, busy: bool, online: bool) -> Runner {
        Runner { org: "o".into(), id: 1, name: name.into(), online, busy, labels: Vec::new(), busy_since: None, busy_today: Duration::ZERO }
    }

    #[test]
    fn busiest_hosts_and_runners_first() {
        let hosts = group(vec![runner("run1-01", false, true), runner("run2-01", true, true), runner("run1-02", true, true), runner("run2-02", false, false), runner("run2-03", true, true)]);
        assert_eq!(hosts.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), ["run2", "run1"]);
        assert_eq!(hosts[0].busy(), 2);
        assert_eq!(hosts[0].offline(), 1);
        assert_eq!(hosts[0].runners.last().unwrap().name, "run2-02");
        assert_eq!(hosts[1].runners[0].name, "run1-02");
    }

    #[test]
    fn counts_busy_time_between_samples() {
        let t = |s: u64| UNIX_EPOCH + Duration::from_secs(1_800_000_000 + s);
        let sample = |pairs: &[(&str, bool)]| pairs.iter().map(|(k, b)| (k.to_string(), *b)).collect::<HashMap<_, _>>();
        let (mut total, mut since) = (HashMap::new(), HashMap::new());
        // First sample: nothing to count yet; "a" was already busy.
        let s0 = sample(&[("a", true), ("b", false)]);
        account(&mut total, &mut since, None, &s0, t(0));
        assert!(total.is_empty());
        assert_eq!(since.get("a"), Some(&None));
        // 60 s later: "a" still busy (60 s), "b" went busy (30 s, since halfway).
        let s1 = sample(&[("a", true), ("b", true)]);
        account(&mut total, &mut since, Some(&(t(0), s0)), &s1, t(60));
        assert_eq!(total["a"], 60.0);
        assert_eq!(total["b"], 30.0);
        assert_eq!(since["b"], Some(t(30)));
        // "a" finished: half the gap; a 10-minute gap isn't counted at all.
        let s2 = sample(&[("a", false), ("b", true)]);
        account(&mut total, &mut since, Some(&(t(60), s1.clone())), &s2, t(120));
        assert_eq!(total["a"], 90.0);
        assert!(!since.contains_key("a"));
        account(&mut total, &mut since, Some(&(t(120), s2)), &s1, t(720));
        assert_eq!(total["b"], 90.0);
    }

    #[test]
    fn sparkline_series_keeps_the_peak_of_each_slot() {
        let mut series = HashMap::new();
        let t0 = UNIX_EPOCH + Duration::from_secs(SLOT_SECS * 1000);
        let busy = |n: usize| (0..3).map(|i| runner(&format!("run3-{i}"), i < n, true)).collect::<Vec<_>>();
        record(&mut series, &busy(1), t0);
        record(&mut series, &busy(3), t0 + Duration::from_secs(60));
        record(&mut series, &busy(2), t0 + Duration::from_secs(120));
        record(&mut series, &busy(0), t0 + Duration::from_secs(SLOT_SECS * 2));
        let now = t0 + Duration::from_secs(SLOT_SECS * 2 + 30);
        let s = recent(&series, "run3", now);
        assert_eq!(s.len(), SERIES_SLOTS);
        assert_eq!(s[SERIES_SLOTS - 3..], [Some(3), None, Some(0)]);
        assert_eq!(recent(&series, ALL_HOSTS, now)[SERIES_SLOTS - 3], Some(3));
        // A day later the old slots are gone.
        record(&mut series, &busy(1), t0 + Duration::from_secs(SLOT_SECS * (SLOTS_KEPT + 5)));
        assert_eq!(series["run3"].len(), 1);
    }

    #[test]
    fn saved_day_round_trips() {
        let series = HashMap::from([("run1".to_string(), BTreeMap::from([(2_999_999, 3u16)]))]);
        let s = Saved { day: "2026-12-13".into(), since: 1_800_000_000, busy: HashMap::from([("o/run1-01".to_string(), 90.5)]), series };
        assert_eq!(serde_json::from_slice::<Saved>(&serde_json::to_vec(&s).unwrap()).unwrap(), s);
        // Files from before the sparklines still load.
        let old: Saved = serde_json::from_str(r#"{"day":"2026-12-15","since":1797346996,"busy":{}}"#).unwrap();
        assert!(old.series.is_empty());
    }

    #[test]
    fn a_sleep_does_not_invent_a_busy_time() {
        let t = |s: u64| UNIX_EPOCH + Duration::from_secs(1_800_000_000 + s);
        let sample = |a: bool, b: bool| HashMap::from([("a".to_string(), a), ("b".to_string(), b)]);
        let (mut total, mut since) = (HashMap::new(), HashMap::from([("b".to_string(), Some(t(0)))]));
        // Ten hours asleep: "a" was idle before, "b" busy. Both are busy now, since who knows when.
        account(&mut total, &mut since, Some(&(t(0), sample(false, true))), &sample(true, true), t(36_000));
        assert_eq!(since, HashMap::from([("a".to_string(), None), ("b".to_string(), None)]));
        assert!(total.is_empty());
    }

    /// GitHub, as far as the poller knows: answers by path and token.
    struct FakeGitHub {
        url: String,
        /// What each organization answers for each token: a status, and runners as
        /// (name, busy). Anything not listed is refused.
        answers: Arc<Mutex<HashMap<(&'static str, &'static str), Answer>>>,
        calls: Arc<Mutex<usize>>,
        /// How often a token was looked up.
        lookups: Arc<Mutex<usize>>,
        /// What each `gh` login has, by [`Login`].
        own: Arc<Mutex<&'static str>>,
        wsl: Arc<Mutex<Option<&'static str>>>,
    }

    type Answer = (u16, Vec<(&'static str, bool)>);

    impl FakeGitHub {
        fn new() -> Self {
            use std::io::{BufRead, BufReader, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let fake = Self { url, answers: Arc::default(), calls: Arc::default(), lookups: Arc::default(), own: Arc::default(), wsl: Arc::default() };
            let (answers, calls) = (fake.answers.clone(), fake.calls.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let lines: Vec<String> = BufReader::new(stream.try_clone().unwrap()).lines().map_while(Result::ok).take_while(|l| !l.is_empty()).collect();
                    let path = lines[0].split(' ').nth(1).unwrap().to_string();
                    let token = lines.iter().find_map(|l| l.to_lowercase().strip_prefix("authorization: bearer ").map(str::to_string)).unwrap_or_default();
                    *calls.lock().unwrap() += 1;
                    let answers = answers.lock().unwrap();
                    let answer = |org: &str| answers.iter().find(|((t, o), _)| *t == token && *o == org).map(|(_, a)| a.clone());
                    let (status, body) = if path.starts_with("/user/orgs") {
                        (answer("*").map_or(200, |a| a.0), r#"[{"login":"acme"},{"login":"beta"}]"#.to_string())
                    } else {
                        let (status, runners) = answer(path.split('/').nth(2).unwrap()).unwrap_or((403, Vec::new()));
                        let runners: Vec<_> = runners.iter().map(|(name, busy)| format!(r#"{{"id":1,"name":"{name}","status":"online","busy":{busy},"labels":[]}}"#)).collect();
                        (status, format!(r#"{{"total_count":{},"runners":[{}]}}"#, runners.len(), runners.join(",")))
                    };
                    let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                }
            });
            fake
        }

        fn answer(&self, token: &'static str, org: &'static str, status: u16, runners: &[(&'static str, bool)]) {
            self.answers.lock().unwrap().insert((token, org), (status, runners.to_vec()));
        }

        fn poller(&self) -> Poller {
            let (own, wsl) = (self.own.clone(), self.wsl.clone());
            let lookups = self.lookups.clone();
            let find = move |login| {
                *lookups.lock().unwrap() += 1;
                match login {
                    Login::Own => Some(own.lock().unwrap().to_string()).filter(|t| !t.is_empty()),
                    Login::Wsl => wsl.lock().unwrap().map(str::to_string),
                }
            };
            Poller::new(GitHubClient::with(&self.url, Box::new(find)), None, Box::new(|| ("2026-12-21".into(), UNIX_EPOCH)))
        }
    }

    /// A poller and a clock to poll it by.
    struct Clock {
        poller: Poller,
        /// The panel shows.
        active: bool,
        start: Instant,
        secs: u64,
    }

    impl Clock {
        fn new(fake: &FakeGitHub) -> Self {
            Self { poller: fake.poller(), active: true, start: Instant::now(), secs: 0 }
        }

        fn at(&self) -> SystemTime {
            UNIX_EPOCH + Duration::from_secs(1_800_000_000 + self.secs)
        }

        fn after(&mut self, secs: u64, clicked: bool) -> Snapshot {
            self.secs += secs;
            let now = self.start + Duration::from_secs(self.secs);
            self.poller.round(self.active, clicked, now, self.at())
        }
    }

    fn names(s: &Snapshot) -> Vec<&str> {
        s.hosts.iter().flat_map(|h| &h.runners).map(|r| r.name.as_str()).collect()
    }

    const FIX: &str = "gh auth refresh -h github.com -s admin:org";

    #[test]
    fn the_way_to_fix_the_login_stays_until_it_is_fixed() {
        let fake = FakeGitHub::new();
        *fake.own.lock().unwrap() = "narrow";
        fake.answer("wide", "acme", 200, &[("run1-01", true)]);
        let mut c = Clock::new(&fake);
        for i in 0..5 {
            let s = c.after(30, false);
            assert!(s.error.as_ref().is_some_and(|e| e.contains(FIX)), "poll {i}: {:?}", s.error);
            assert_eq!(s.no_access, ["acme", "beta"]);
        }
        // Asked once, not every time.
        assert_eq!(*fake.calls.lock().unwrap(), 3);
        // Fixed: a click finds out at once.
        *fake.own.lock().unwrap() = "wide";
        let s = c.after(5, true);
        assert_eq!((names(&s), &s.error, &s.no_access[..]), (vec!["run1-01"], &None, &["beta".to_string()][..]));
    }

    #[test]
    fn a_fixed_login_is_found_without_a_click() {
        let fake = FakeGitHub::new();
        *fake.own.lock().unwrap() = "narrow";
        fake.answer("wide", "acme", 200, &[("run1-01", true)]);
        let mut c = Clock::new(&fake);
        c.after(0, false);
        *fake.own.lock().unwrap() = "wide";
        assert!(names(&c.after(240, false)).is_empty(), "not more often than every five minutes");
        assert_eq!(names(&c.after(60, false)), ["run1-01"]);
        // A click also picks up a token that replaced one that still works.
        *fake.own.lock().unwrap() = "wider";
        fake.answer("wider", "beta", 200, &[("run2-01", false)]);
        fake.answer("wider", "acme", 200, &[("run1-01", true)]);
        assert_eq!(names(&c.after(10, false)), ["run1-01"]);
        assert_eq!(names(&c.after(10, true)), ["run1-01", "run2-01"]);
    }

    #[test]
    fn looks_for_a_login_only_while_the_panel_shows() {
        let fake = FakeGitHub::new();
        *fake.own.lock().unwrap() = "narrow";
        fake.answer("wide", "acme", 200, &[("run1-01", true)]);
        let lookups = || *fake.lookups.lock().unwrap();
        let mut c = Clock::new(&fake);
        c.active = false;
        // Eight hours closed: this system's login and WSL's, once each.
        for _ in 0..8 * 60 {
            assert!(c.after(60, false).error.is_some());
        }
        assert_eq!(lookups(), 2);
        // Opening the panel finds the repaired login at once.
        *fake.own.lock().unwrap() = "wide";
        c.active = true;
        assert_eq!(names(&c.after(1, false)), ["run1-01"]);
        // Closed again, the login that worked is replaced: that's worth one look.
        c.active = false;
        fake.answer("wide", "acme", 403, &[]);
        fake.answer("wider", "acme", 200, &[("run1-01", true)]);
        *fake.own.lock().unwrap() = "wider";
        c.after(60, false);
        for _ in 0..5 {
            c.after(60, false);
        }
        assert_eq!(names(&c.after(60, false)), ["run1-01"]);
        *fake.own.lock().unwrap() = "narrow";
        fake.answer("wider", "acme", 403, &[]);
        c.after(600, false);
        let before = lookups();
        for _ in 0..60 {
            assert!(names(&c.after(60, false)).is_empty());
        }
        assert!(lookups() - before <= 2, "{} more", lookups() - before);
    }

    #[test]
    fn wsl_login_can_be_tried_again() {
        let fake = FakeGitHub::new();
        *fake.own.lock().unwrap() = "narrow";
        *fake.wsl.lock().unwrap() = Some("wsl-1");
        fake.answer("wsl-1", "acme", 200, &[("run1-01", false)]);
        let mut c = Clock::new(&fake);
        assert_eq!(names(&c.after(0, false)), ["run1-01"]);
        // WSL's token is replaced: GitHub refuses the old one, and this system's login
        // still can't list runners.
        fake.answer("wsl-1", "acme", 401, &[]);
        fake.answer("wsl-1", "beta", 401, &[]);
        fake.answer("wsl-2", "acme", 200, &[("run1-01", true)]);
        *fake.wsl.lock().unwrap() = Some("wsl-2");
        let s = c.after(3600, false);
        assert_eq!((names(&s), &s.error), (vec!["run1-01"], &None));
        // WSL is down when it's needed: that's not the last word either.
        fake.answer("wsl-2", "acme", 401, &[]);
        *fake.wsl.lock().unwrap() = None;
        assert!(c.after(3600, false).error.is_some_and(|e| e.contains(FIX)));
        fake.answer("wsl-3", "acme", 200, &[("run1-01", true)]);
        *fake.wsl.lock().unwrap() = Some("wsl-3");
        assert_eq!(names(&c.after(300, false)), ["run1-01"]);
    }

    #[test]
    fn a_failed_poll_keeps_the_last_list() {
        let fake = FakeGitHub::new();
        *fake.own.lock().unwrap() = "t";
        fake.answer("t", "acme", 200, &[("run1-01", false)]);
        fake.answer("t", "beta", 200, &[("run2-01", true)]);
        let mut c = Clock::new(&fake);
        c.after(0, false);
        let good = c.at();
        // One organization fails: its runners stay, and aren't counted meanwhile.
        fake.answer("t", "beta", 502, &[]);
        fake.answer("t", "acme", 200, &[("run1-01", true)]);
        let s = c.after(60, false);
        assert_eq!(names(&s), ["run1-01", "run2-01"]);
        assert_eq!((s.error.as_deref(), s.checked), (Some("GitHub: unexpected HTTP 502"), Some(good)));
        assert_eq!(s.hosts[1].busy_today(), Duration::ZERO);
        // Both fail.
        fake.answer("t", "acme", 502, &[]);
        let s = c.after(30, false);
        assert_eq!(names(&s).len(), 2);
        // Back: the time since its own last sample counts, and it knows since when.
        fake.answer("t", "beta", 200, &[("run2-01", true)]);
        fake.answer("t", "acme", 200, &[("run1-01", true)]);
        let s = c.after(30, false);
        assert_eq!((s.error, s.checked), (None, Some(c.at())));
        let r = |name: &str| s.hosts.iter().flat_map(|h| &h.runners).find(|r| r.name == name).unwrap().clone();
        assert_eq!(r("run2-01").busy_today, Duration::from_secs(120));
        assert_eq!(r("run1-01").busy_today, Duration::from_secs(90));
        assert_eq!(r("run1-01").busy_since, Some(good + Duration::from_secs(30)));
        // Overnight, a failed poll doesn't claim they were busy all along.
        fake.answer("t", "beta", 502, &[]);
        fake.answer("t", "acme", 502, &[]);
        let s = c.after(36_000, false);
        assert!(s.hosts.iter().flat_map(|h| &h.runners).all(|r| r.busy && r.busy_since.is_none()));
    }

    #[test]
    fn midnight_starts_the_count_again_but_not_the_job() {
        let fake = FakeGitHub::new();
        *fake.own.lock().unwrap() = "t";
        fake.answer("t", "acme", 200, &[("run1-01", false)]);
        let mut c = Clock::new(&fake);
        let day = Arc::new(Mutex::new("2026-12-21".to_string()));
        let today = day.clone();
        c.poller.today = Box::new(move || (today.lock().unwrap().clone(), UNIX_EPOCH));
        c.after(0, false);
        fake.answer("t", "acme", 200, &[("run1-01", true)]);
        c.after(60, false);
        let since = Some(c.at() - Duration::from_secs(30));
        *day.lock().unwrap() = "2026-12-22".into();
        let r = c.after(60, false).hosts[0].runners[0].clone();
        assert_eq!((r.busy_since, r.busy_today), (since, Duration::ZERO));
        // Asleep over the next midnight: since when isn't known.
        *day.lock().unwrap() = "2026-12-23".into();
        assert_eq!(c.after(36_000, false).hosts[0].runners[0].busy_since, None);
    }

    /// Clicking refresh is what checks the login again; opening the panel isn't.
    #[test]
    fn refresh_checks_the_login_again() {
        let fake = FakeGitHub::new();
        *fake.own.lock().unwrap() = "narrow";
        fake.answer("wide", "acme", 200, &[("run1-01", true)]);
        let (done, polled) = channel();
        let w = RunnersWatcher::start(fake.poller(), move || {
            let _ = done.send(());
        });
        let wait = |what: &dyn Fn(&Snapshot) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !what(&w.get()) {
                assert!(Instant::now() < deadline, "{:?}", w.get());
                let _ = polled.recv_timeout(Duration::from_millis(100));
            }
        };
        w.set_active(true);
        wait(&|s| s.error.is_some() && !s.loading);
        *fake.own.lock().unwrap() = "wide";
        w.refresh();
        wait(&|s| s.error.is_none() && !s.hosts.is_empty());
    }

    #[test]
    fn the_saved_day_is_replaced_whole() {
        let dir = std::env::temp_dir().join(format!("nterm-runners-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("runners-today.json");
        let s = Saved { day: "2026-12-21".into(), since: 1, ..Saved::default() };
        std::fs::write(&path, "x".repeat(100_000)).unwrap();
        // Someone reading the old file still has all of it: the new one isn't written over it.
        let mut old = std::fs::File::open(&path).unwrap();
        write_whole(&path, &s).unwrap();
        let mut text = String::new();
        std::io::Read::read_to_string(&mut old, &mut text).unwrap();
        assert_eq!(text.len(), 100_000);
        assert_eq!(serde_json::from_slice::<Saved>(&std::fs::read(&path).unwrap()).unwrap(), s);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The whole watcher against the real API, two samples:
    /// cargo test -p nterm-git live_watcher -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_watcher() {
        let path = std::env::temp_dir().join("nterm-runners-test.json");
        let _ = std::fs::remove_file(&path);
        let w = RunnersWatcher::new(Some(path.clone()), Box::new(|| ("2026-12-13".into(), SystemTime::now())), || {});
        w.set_active(true);
        std::thread::sleep(Duration::from_secs(75));
        let snap = w.get();
        assert!(snap.error.is_none(), "{:?}", snap.error);
        let busy: Vec<_> = snap.hosts.iter().flat_map(|h| &h.runners).filter(|r| r.busy).collect();
        println!("{} hosts, {} busy, no access: {:?}", snap.hosts.len(), busy.len(), snap.no_access);
        for h in snap.hosts.iter().take(6) {
            println!("{} {}/{} today {:?}", h.name, h.busy(), h.runners.len(), h.busy_today());
        }
        assert!(snap.hosts.iter().any(|h| h.busy_today() > Duration::ZERO) || busy.is_empty());
        let saved: Saved = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        println!("saved {} runners' busy time", saved.busy.len());
    }

    /// Against the real API: cargo test -p nterm-git live_runners -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_runners() {
        let mut client = GitHubClient::new();
        let orgs: Vec<Org> = client.get("/user/orgs?per_page=100").unwrap();
        let mut all = Vec::new();
        for o in orgs {
            match org_runners(&mut client, &o.login) {
                Ok(rs) => all.extend(rs),
                Err(e) => println!("{}: {e}", o.login),
            }
        }
        for h in group(all) {
            println!("{} {}/{} busy, {} offline", h.name, h.busy(), h.runners.len(), h.offline());
        }
    }
}
