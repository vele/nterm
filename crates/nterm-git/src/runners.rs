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
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::github::{ApiError, GitHubClient};

const ACTIVE_EVERY: Duration = Duration::from_secs(30);
const BACKGROUND_EVERY: Duration = Duration::from_secs(60);
/// How often to list the token's organizations again.
const ORGS_EVERY: Duration = Duration::from_secs(30 * 60);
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
    pub error: Option<String>,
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

pub struct RunnersWatcher {
    state: Arc<Mutex<State>>,
    tx: Sender<()>,
}

impl RunnersWatcher {
    /// `save` keeps the day's busy time across restarts; `today` says what day it is.
    pub fn new(save: Option<PathBuf>, today: Today, on_update: impl Fn() + Send + 'static) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let (tx, rx) = channel();
        let shared = state.clone();
        std::thread::Builder::new().name("github-runners".into()).spawn(move || poll(&shared, &rx, save, today, on_update)).ok();
        Self { state, tx }
    }

    /// Poll faster while the panel shows.
    pub fn set_active(&self, active: bool) {
        let Ok(mut s) = self.state.lock() else { return };
        if s.active != active {
            s.active = active;
            if active {
                let _ = self.tx.send(());
            }
        }
    }

    /// Keep sampling while the panel is closed, so busy time covers the whole day.
    pub fn set_background(&self, on: bool) {
        let Ok(mut s) = self.state.lock() else { return };
        if s.background != on {
            s.background = on;
            let _ = self.tx.send(());
        }
    }

    pub fn refresh(&self) {
        let _ = self.tx.send(());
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

fn poll(state: &Mutex<State>, rx: &Receiver<()>, save: Option<PathBuf>, today: Today, notify: impl Fn()) {
    let mut client = GitHubClient::new();
    let (mut day, _) = today();
    let mut saved = save.as_ref().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice::<Saved>(&b).ok()).unwrap_or_default();
    if saved.day != day {
        // Yesterday's busy time starts over; the sparklines carry on.
        saved = Saved { day: day.clone(), series: std::mem::take(&mut saved.series), ..Saved::default() };
    }
    let mut orgs: Vec<String> = Vec::new();
    let mut no_access: Vec<String> = Vec::new();
    // Organizations without runners, skipped until the organizations are listed again.
    let mut empty: Vec<String> = Vec::new();
    let mut orgs_at: Option<Instant> = None;
    // The last sample: when, and which runners ("org/name") were busy.
    let mut last: Option<(SystemTime, HashMap<String, bool>)> = None;
    let mut busy_since: HashMap<String, Option<SystemTime>> = HashMap::new();
    // Whether WSL's GitHub login was tried after this one was refused everywhere.
    let mut tried_wsl = false;
    let mut wait = Duration::ZERO;
    loop {
        match rx.recv_timeout(wait) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let (active, background) = match state.lock() {
            Ok(s) => (s.active, s.background),
            Err(_) => return,
        };
        if !active && !background {
            wait = Duration::from_secs(3600);
            continue;
        }
        wait = if active { ACTIVE_EVERY } else { BACKGROUND_EVERY };
        if !client.has_token() {
            set(state, &notify, |s| s.snap.error = Some("Set GITHUB_TOKEN or run `gh auth login` to see your runners".into()));
            continue;
        }
        set(state, &notify, |s| s.snap.loading = true);

        if orgs_at.is_none_or(|at| at.elapsed() >= ORGS_EVERY) {
            match client.get::<Vec<Org>>("/user/orgs?per_page=100") {
                Ok(list) => {
                    orgs = list.into_iter().map(|o| o.login).collect();
                    no_access.clear();
                    empty.clear();
                    orgs_at = Some(Instant::now());
                }
                Err(e) if orgs.is_empty() => {
                    set(state, &notify, |s| {
                        s.snap.error = Some(e.to_string());
                        s.snap.loading = false;
                    });
                    continue;
                }
                Err(_) => {}
            }
        }

        let now = SystemTime::now();
        let mut runners = Vec::new();
        let mut error = None;
        let visible: Vec<String> = orgs.iter().filter(|o| !no_access.contains(o) && !empty.contains(o)).cloned().collect();
        let mut denied = 0;
        for org in &visible {
            match org_runners(&mut client, org) {
                Ok(rs) if rs.is_empty() => empty.push(org.clone()),
                Ok(rs) => runners.extend(rs),
                Err(ApiError::Forbidden(_) | ApiError::NotFound { .. }) => {
                    no_access.push(org.clone());
                    denied += 1;
                }
                Err(e) => error = Some(e.to_string()),
            }
        }
        // Refused by every organization: the token most likely lacks the
        // admin:org scope. On Windows, WSL's gh login may have it.
        let all_denied = denied > 0 && denied == visible.len() && runners.is_empty();
        if all_denied && !tried_wsl {
            tried_wsl = true;
            if client.use_wsl_token() {
                log::info!("runners: the GitHub token was refused by every organization; trying WSL's gh login");
                no_access.clear();
                empty.clear();
                orgs_at = None;
                wait = Duration::ZERO;
                continue;
            }
        }
        if all_denied && error.is_none() {
            error = Some("Your GitHub login can't list runners. Run `gh auth refresh -h github.com -s admin:org`".into());
        }

        // A new day starts the count again.
        let (d, _) = today();
        if d != day {
            day = d;
            saved = Saved { day: day.clone(), series: std::mem::take(&mut saved.series), ..Saved::default() };
            last = None;
        }
        if saved.since == 0 {
            saved.since = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        }
        let busy_now: HashMap<String, bool> = runners.iter().map(|r| (key(r), r.busy)).collect();
        account(&mut saved.busy, &mut busy_since, last.as_ref(), &busy_now, now);
        if !runners.is_empty() || error.is_none() {
            last = Some((now, busy_now));
        }
        if !runners.is_empty() {
            record(&mut saved.series, &runners, now);
        }
        if let Some(path) = &save
            && let Ok(json) = serde_json::to_vec(&saved)
        {
            let _ = std::fs::write(path, json);
        }
        for r in &mut runners {
            let k = key(r);
            r.busy_since = busy_since.get(&k).copied().flatten();
            r.busy_today = Duration::from_secs_f64(saved.busy.get(&k).copied().unwrap_or(0.0));
        }
        let mut hosts = group(runners);
        for h in &mut hosts {
            h.series = recent(&saved.series, &h.name, now);
        }
        let series = recent(&saved.series, ALL_HOSTS, now);
        let since = UNIX_EPOCH + Duration::from_secs(saved.since);
        let (orgs_seen, denied) = (orgs.iter().filter(|o| !no_access.contains(o)).cloned().collect(), no_access.clone());
        set(state, &notify, |s| {
            s.snap = Snapshot { hosts, orgs: orgs_seen, no_access: denied, error, checked: Some(now), counting_since: Some(since), loading: false, series };
        });
    }
}

/// Add the time since the last sample to each runner's busy total (all of it if
/// busy at both samples, half if at one), and note when runners went busy.
fn account(total: &mut HashMap<String, f64>, busy_since: &mut HashMap<String, Option<SystemTime>>, last: Option<&(SystemTime, HashMap<String, bool>)>, busy_now: &HashMap<String, bool>, now: SystemTime) {
    if let Some((at, before)) = last {
        let gap = now.duration_since(*at).unwrap_or_default();
        if gap <= MAX_GAP {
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
        }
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
