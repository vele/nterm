//! Background refreshing of repository status for terminal panes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::github::{ApiError, FoundPr, GitHubClient};
use crate::repo::{LocalRepo, read_local};
use crate::{Checks, GitHubRepo, Head, PullRequest, RepoStatus};

/// How often local repository state is re-read.
const LOCAL_INTERVAL: Duration = Duration::from_secs(3);
/// How often GitHub data is refreshed per repository and branch.
const GITHUB_INTERVAL: Duration = Duration::from_secs(60);
/// Unauthenticated requests are limited to 60 an hour, so poll less often.
const GITHUB_INTERVAL_NO_TOKEN: Duration = Duration::from_secs(5 * 60);
/// GitHub results for branches no pane is on are dropped after this long.
const GITHUB_CACHE_TTL: Duration = Duration::from_secs(10 * 60);

/// Watches the repositories that panes' working directories are in, on a
/// background thread.
///
/// Every method is cheap and non-blocking (apart from a briefly held lock), so
/// they can be called from the UI thread. Local state is refreshed every few
/// seconds and immediately when a target changes; GitHub data about once a
/// minute per repository and branch (every five minutes without a token), and
/// immediately when the branch or its pushed commit changes. Panes in the same
/// repository share the work.
///
/// Dropping the watcher stops the thread; it is not joined, so a request in
/// flight can't block the caller.
pub struct GitWatcher {
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

#[derive(Default)]
struct State {
    panes: HashMap<u64, Pane>,
    /// Latest status of each repository some pane is in, by root.
    repos: HashMap<PathBuf, RepoStatus>,
    /// Set when the worker should refresh without waiting for the interval.
    refresh_requested: bool,
    shutdown: bool,
}

struct Pane {
    target: Target,
    /// Root of the repository the pane was last found to be in.
    root: Option<PathBuf>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Target {
    cwd: String,
    distro: Option<String>,
}

impl GitWatcher {
    /// Starts the background thread. `on_update` is called from that thread
    /// whenever some pane's status changes, e.g. to request a redraw.
    pub fn new(on_update: impl Fn() + Send + 'static) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            wake: Condvar::new(),
        });
        let worker = Worker::new(shared.clone(), Box::new(on_update));
        thread::Builder::new()
            .name("nterm-git".into())
            .spawn(move || worker.run())
            .expect("failed to spawn the nterm-git thread");
        Self { shared }
    }

    /// Sets the working directory of a pane, as reported by its shell.
    /// `distro` is the WSL distro the path belongs to, if any.
    pub fn set_target(&self, pane_key: u64, cwd: String, distro: Option<String>) {
        let target = Target { cwd, distro };
        let mut state = self.shared.lock();
        match state.panes.get_mut(&pane_key) {
            Some(pane) if pane.target == target => return,
            // Keep the old root until the worker has resolved the new one, so
            // moving around inside a repository doesn't make the status flicker.
            Some(pane) => pane.target = target,
            None => {
                state.panes.insert(pane_key, Pane { target, root: None });
            }
        }
        state.refresh_requested = true;
        self.shared.wake.notify_one();
    }

    /// Stops watching a pane.
    pub fn remove(&self, pane_key: u64) {
        self.shared.lock().panes.remove(&pane_key);
    }

    /// The latest status for a pane, or `None` if its directory isn't inside
    /// a git repository (or hasn't been looked at yet).
    pub fn get(&self, pane_key: u64) -> Option<RepoStatus> {
        let state = self.shared.lock();
        let root = state.panes.get(&pane_key)?.root.as_ref()?;
        state.repos.get(root).cloned()
    }

    /// Re-reads local state now instead of at the next interval, e.g. when a
    /// command finishes. GitHub data is refetched too if the branch or its
    /// pushed commit changed.
    pub fn refresh(&self) {
        self.shared.lock().refresh_requested = true;
        self.shared.wake.notify_one();
    }
}

impl Drop for GitWatcher {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.wake.notify_one();
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What GitHub data is fetched for: a repository plus a branch or, when
/// detached, a commit.
#[derive(Clone, PartialEq, Eq, Hash)]
struct GitHubKey {
    origin: GitHubRepo,
    upstream: Option<GitHubRepo>,
    head: GitHubHead,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum GitHubHead {
    Branch(String),
    Commit(String),
}

/// Cached GitHub results for one [`GitHubKey`].
#[derive(Default)]
struct GitHubEntry {
    fetched_at: Option<Instant>,
    /// Local commit the last fetch was for (the pushed branch tip or the
    /// detached `HEAD`); when it moves, the data is refetched right away.
    fetched_for: Option<String>,
    last_used: Option<Instant>,
    pr: Option<PullRequest>,
    checks: Option<Checks>,
    error: Option<String>,
}

struct Worker {
    shared: Arc<Shared>,
    on_update: Box<dyn Fn() + Send>,
    github: GitHubClient,
    cache: HashMap<GitHubKey, GitHubEntry>,
}

/// Result of one local refresh pass.
struct Snapshot {
    /// Each pane's target as it was read, and the repository root found.
    panes: Vec<(u64, Target, Option<PathBuf>)>,
    repos: HashMap<PathBuf, LocalRepo>,
}

impl Worker {
    fn new(shared: Arc<Shared>, on_update: Box<dyn Fn() + Send>) -> Self {
        Self {
            shared,
            on_update,
            github: GitHubClient::new(),
            cache: HashMap::new(),
        }
    }

    fn run(mut self) {
        while let Some(targets) = self.wait() {
            let snapshot = scan(targets);
            self.publish(&snapshot);
            self.refresh_github(&snapshot);
        }
    }

    /// Waits until the next local refresh is due or requested, and returns
    /// the panes' targets; `None` on shutdown.
    fn wait(&self) -> Option<Vec<(u64, Target)>> {
        let deadline = Instant::now() + LOCAL_INTERVAL;
        let mut state = self.shared.lock();
        loop {
            if state.shutdown {
                return None;
            }
            let now = Instant::now();
            if state.refresh_requested || now >= deadline {
                break;
            }
            state = self
                .shared
                .wake
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        state.refresh_requested = false;
        Some(
            state
                .panes
                .iter()
                .map(|(&key, pane)| (key, pane.target.clone()))
                .collect(),
        )
    }

    /// Fetches GitHub data that is due, publishing after each repository.
    /// Stops early when a pane's target changes, so local state is never held
    /// up by more than one repository's requests.
    fn refresh_github(&mut self, snapshot: &Snapshot) {
        let interval = if self.github.has_token() {
            GITHUB_INTERVAL
        } else {
            GITHUB_INTERVAL_NO_TOKEN
        };
        let now = Instant::now();
        self.cache.retain(|_, e| {
            e.last_used
                .is_some_and(|t| now.saturating_duration_since(t) < GITHUB_CACHE_TTL)
        });

        for local in snapshot.repos.values() {
            let Some((key, trigger)) = github_key(local) else {
                continue;
            };
            let entry = self.cache.entry(key.clone()).or_default();
            let due = match entry.fetched_at {
                None => true,
                Some(at) => entry.fetched_for != trigger || at.elapsed() >= interval,
            };
            if !due {
                continue;
            }
            {
                let state = self.shared.lock();
                if state.shutdown || state.refresh_requested {
                    return;
                }
            }
            let result = fetch(&mut self.github, &key, local);
            let entry = self.cache.entry(key).or_default();
            entry.fetched_at = Some(Instant::now());
            entry.fetched_for = trigger;
            match result {
                Ok((pr, checks)) => {
                    entry.pr = pr;
                    entry.checks = checks;
                    entry.error = None;
                }
                // Keep showing the last good data alongside the error.
                Err(err) => {
                    log::debug!("GitHub refresh for {} failed: {err}", local.name);
                    entry.error = Some(err.to_string());
                }
            }
            self.publish(snapshot);
        }
    }

    /// Publishes statuses built from `snapshot` and the GitHub cache, and
    /// notifies the app if anything changed.
    fn publish(&mut self, snapshot: &Snapshot) {
        let now = Instant::now();
        let mut repos = HashMap::new();
        for (root, local) in &snapshot.repos {
            let entry = github_key(local).and_then(|(key, _)| self.cache.get_mut(&key));
            let (pr, checks, github_error) = match entry {
                Some(entry) => {
                    entry.last_used = Some(now);
                    (entry.pr.clone(), entry.checks, entry.error.clone())
                }
                None => (None, None, None),
            };
            repos.insert(
                root.clone(),
                RepoStatus {
                    root: local.root.clone(),
                    name: local.name.clone(),
                    head: local.head.clone(),
                    remote: local.remote.clone(),
                    pr,
                    checks,
                    github_error,
                },
            );
        }

        let mut state = self.shared.lock();
        let mut changed = state.repos != repos;
        for (key, target, root) in &snapshot.panes {
            match state.panes.get_mut(key) {
                // Skip panes whose target changed since the scan; the next
                // pass (already requested) resolves them.
                Some(pane) if pane.target == *target && pane.root != *root => {
                    pane.root = root.clone();
                    changed = true;
                }
                _ => {}
            }
        }
        state.repos = repos;
        let notify = changed && !state.shutdown;
        drop(state);
        if notify {
            (self.on_update)();
        }
    }
}

/// Reads the local state of every pane's repository. Panes sharing a
/// directory or repository share the work.
fn scan(targets: Vec<(u64, Target)>) -> Snapshot {
    let mut by_target: HashMap<Target, Option<PathBuf>> = HashMap::new();
    let mut repos = HashMap::new();
    let mut panes = Vec::with_capacity(targets.len());
    for (key, target) in targets {
        let root = by_target
            .entry(target.clone())
            .or_insert_with(|| {
                let local = read_local(&target.cwd, target.distro.as_deref())?;
                let root = local.root.clone();
                repos.insert(root.clone(), local);
                Some(root)
            })
            .clone();
        panes.push((key, target, root));
    }
    Snapshot { panes, repos }
}

/// The cache key for a repository's GitHub data, plus the local commit whose
/// change should trigger an immediate refetch.
fn github_key(local: &LocalRepo) -> Option<(GitHubKey, Option<String>)> {
    let origin = local.remote.clone()?;
    let (head, trigger) = match (&local.head, &local.remote_branch) {
        (Head::Branch(_), Some(branch)) => {
            (GitHubHead::Branch(branch.clone()), local.remote_sha.clone())
        }
        (Head::Detached(_), _) => {
            let sha = local.head_sha.clone()?;
            (GitHubHead::Commit(sha.clone()), Some(sha))
        }
        (Head::Branch(_), None) => return None,
    };
    Some((
        GitHubKey {
            origin,
            upstream: local.upstream_remote.clone(),
            head,
        },
        trigger,
    ))
}

/// Fetches the pull request and CI state for `key`.
fn fetch(
    github: &mut GitHubClient,
    key: &GitHubKey,
    local: &LocalRepo,
) -> Result<(Option<PullRequest>, Option<Checks>), ApiError> {
    let (pr, sha, checks_repo) = match &key.head {
        GitHubHead::Branch(branch) => {
            let owner = key.origin.owner.as_str();
            let mut found = github
                .find_pr(&key.origin, owner, branch)?
                .map(|f| (f, &key.origin));
            // With `origin` a fork, the pull request lives in `upstream`.
            if found.is_none()
                && let Some(upstream) = &key.upstream
            {
                found = github
                    .find_pr(upstream, owner, branch)?
                    .map(|f| (f, upstream));
            }
            match found {
                Some((FoundPr { pr, head_sha }, repo)) => (Some(pr), Some(head_sha), repo),
                // No pull request: report CI for the pushed branch tip, if known.
                None => (None, local.remote_sha.clone(), &key.origin),
            }
        }
        GitHubHead::Commit(sha) => (None, Some(sha.clone()), &key.origin),
    };
    let checks = match sha {
        Some(sha) => Some(github.checks(checks_repo, &sha)?),
        None => None,
    };
    Ok((pr, checks))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::tests::{TempDir, make_repo};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn wait_for(mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn github_key_for_branch_and_detached() {
        let local = |head: Head, remote_branch: Option<&str>| LocalRepo {
            root: PathBuf::from("/r"),
            git_dir: PathBuf::from("/r/.git"),
            common_dir: PathBuf::from("/r/.git"),
            name: "r".into(),
            head,
            head_sha: Some("ab".repeat(20)),
            remote: Some(GitHubRepo {
                owner: "o".into(),
                repo: "r".into(),
            }),
            upstream_remote: None,
            remote_branch: remote_branch.map(Into::into),
            remote_sha: Some("cd".repeat(20)),
        };
        let (key, trigger) = github_key(&local(Head::Branch("main".into()), Some("main"))).unwrap();
        assert!(key.head == GitHubHead::Branch("main".into()));
        assert_eq!(trigger, Some("cd".repeat(20)));

        let (key, trigger) = github_key(&local(Head::Detached("ababab".into()), None)).unwrap();
        assert!(key.head == GitHubHead::Commit("ab".repeat(20)));
        assert_eq!(trigger, Some("ab".repeat(20)));

        let mut no_remote = local(Head::Branch("main".into()), Some("main"));
        no_remote.remote = None;
        assert!(github_key(&no_remote).is_none());
    }

    #[test]
    fn watcher_tracks_panes_without_network() {
        let tmp = TempDir::new();
        let repo_dir = tmp.path().join("app");
        make_repo(&repo_dir, "ref: refs/heads/main\n");
        // No GitHub remote, so the worker never makes requests.
        std::fs::write(repo_dir.join(".git/config"), "[core]\n\tbare = false\n").unwrap();
        let outside = tmp.path().join("plain");
        std::fs::create_dir_all(&outside).unwrap();

        let updates = Arc::new(AtomicUsize::new(0));
        let counter = updates.clone();
        let watcher = GitWatcher::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });

        let sub = repo_dir.join("src");
        watcher.set_target(1, sub.to_string_lossy().into_owned(), None);
        watcher.set_target(2, repo_dir.to_string_lossy().into_owned(), None);
        watcher.set_target(3, outside.to_string_lossy().into_owned(), None);
        assert!(wait_for(
            || watcher.get(1).is_some() && watcher.get(2).is_some()
        ));
        let status = watcher.get(1).unwrap();
        assert_eq!(status.name, "app");
        assert_eq!(status.head, Head::Branch("main".into()));
        assert_eq!(status.remote, None);
        assert_eq!(watcher.get(2), Some(status));
        assert!(updates.load(Ordering::SeqCst) >= 1);

        // Switching branches is picked up on refresh.
        std::fs::write(repo_dir.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        watcher.refresh();
        assert!(wait_for(|| {
            watcher
                .get(1)
                .is_some_and(|s| s.head == Head::Branch("feature/x".into()))
        }));

        // Moving a pane out of the repository clears its status.
        watcher.set_target(1, outside.to_string_lossy().into_owned(), None);
        assert!(wait_for(|| watcher.get(1).is_none()));
        assert!(watcher.get(3).is_none());

        watcher.remove(2);
        assert!(watcher.get(2).is_none());
    }
}
