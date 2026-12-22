//! Git and GitHub status for nterm's status bar.
//!
//! Local repository state (root, branch or detached commit, `origin` remote) is
//! read straight from the `.git` directory without spawning `git`: pane
//! directories are often WSL paths reached through `\\wsl.localhost`, where
//! spawning git is slow, and git may not be installed on Windows at all.
//!
//! For repositories hosted on GitHub, the open pull request for the current
//! branch and the CI state of its head commit are fetched from the REST API.
//!
//! [`GitWatcher`] does all of this on one background thread; the UI only calls
//! cheap, non-blocking methods on it.

pub mod actions;
mod answers;
pub mod cli;
mod config;
mod github;
pub mod http;
mod remote;
mod repo;
pub mod runners;
mod unfurl;
mod watcher;
mod wsl;

use std::fmt::Write as _;
use std::path::PathBuf;

pub use answers::cached_answers;
pub use remote::parse_github_url;
pub use repo::{LocalRepo, read_local};
pub use unfurl::{GitHubLink, LinkInfo, Unfurler, parse_link};
pub use watcher::GitWatcher;
pub use wsl::host_path;

/// Snapshot of a repository's state, as shown in the status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoStatus {
    /// Root of the working tree, as a host-accessible path.
    pub root: PathBuf,
    /// Display name: the working tree's directory name.
    pub name: String,
    /// What `HEAD` points at.
    pub head: Head,
    /// The `origin` remote, when it is hosted on GitHub.
    pub remote: Option<GitHubRepo>,
    /// The open pull request whose head is the current branch.
    pub pr: Option<PullRequest>,
    /// CI state of the pull request's head commit (or of the branch's pushed
    /// commit when there is no pull request). `None` until fetched.
    pub checks: Option<Checks>,
    /// Why the GitHub data is missing or stale, if it is. Meant for a tooltip;
    /// [`RepoStatus::summary`] does not include it.
    pub github_error: Option<String>,
}

/// What `HEAD` points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Head {
    /// A branch name, e.g. `main`. The branch may not have commits yet.
    Branch(String),
    /// A detached commit, abbreviated to 7 hex digits.
    Detached(String),
}

/// A repository on github.com.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GitHubRepo {
    /// User or organisation that owns the repository.
    pub owner: String,
    /// Repository name, without a `.git` suffix.
    pub repo: String,
}

/// An open pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    /// Pull request number, e.g. `12` for `#12`.
    pub number: u64,
    /// Title of the pull request.
    pub title: String,
    /// Whether the pull request is a draft.
    pub draft: bool,
    /// Web URL of the pull request.
    pub url: String,
}

/// Summary of the CI checks on a commit (check runs plus legacy commit statuses).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Checks {
    /// Overall state derived from the counts.
    pub state: CheckState,
    /// Checks that succeeded.
    pub passed: u32,
    /// Checks that failed, errored, timed out or were cancelled.
    pub failed: u32,
    /// Checks that are queued or running.
    pub pending: u32,
}

/// Overall CI state of a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CheckState {
    /// Every check finished and none failed.
    Passing,
    /// At least one check failed (even if others are still running).
    Failing,
    /// Nothing failed so far, but some checks are still running.
    Pending,
    /// The commit has no checks.
    #[default]
    None,
}

impl Checks {
    /// Builds a summary from counts, deriving [`Checks::state`].
    pub fn from_counts(passed: u32, failed: u32, pending: u32) -> Self {
        let state = if failed > 0 {
            CheckState::Failing
        } else if pending > 0 {
            CheckState::Pending
        } else if passed > 0 {
            CheckState::Passing
        } else {
            CheckState::None
        };
        Self {
            state,
            passed,
            failed,
            pending,
        }
    }
}

impl Head {
    /// The branch name or abbreviated commit, for display.
    pub fn label(&self) -> &str {
        match self {
            Head::Branch(name) | Head::Detached(name) => name,
        }
    }
}

impl RepoStatus {
    /// Renders a compact one-line summary, e.g. `nterm  main  #12 ✓`,
    /// `nterm  main  #12 ✗ 2 failing` or `nterm  a1b2c3d  ● 3 running`.
    pub fn summary(&self) -> String {
        let mut out = format!("{}  {}", self.name, self.head.label());
        let mut sep = "  ";
        if let Some(pr) = &self.pr {
            let _ = write!(out, "{sep}#{}", pr.number);
            if pr.draft {
                out.push_str(" draft");
            }
            sep = " ";
        }
        if let Some(checks) = &self.checks {
            match checks.state {
                CheckState::Passing => {
                    let _ = write!(out, "{sep}✓");
                }
                CheckState::Failing => {
                    let _ = write!(out, "{sep}✗ {} failing", checks.failed);
                }
                CheckState::Pending => {
                    let _ = write!(out, "{sep}● {} running", checks.pending);
                }
                CheckState::None => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(head: Head, pr: Option<u64>, checks: Option<Checks>) -> RepoStatus {
        RepoStatus {
            root: PathBuf::from("/src/nterm"),
            name: "nterm".into(),
            head,
            remote: None,
            pr: pr.map(|number| PullRequest {
                number,
                title: "Add git status".into(),
                draft: false,
                url: format!("https://github.com/vele/nterm/pull/{number}"),
            }),
            checks,
            github_error: None,
        }
    }

    #[test]
    fn check_state_from_counts() {
        assert_eq!(Checks::from_counts(3, 1, 2).state, CheckState::Failing);
        assert_eq!(Checks::from_counts(3, 0, 2).state, CheckState::Pending);
        assert_eq!(Checks::from_counts(3, 0, 0).state, CheckState::Passing);
        assert_eq!(Checks::from_counts(0, 0, 0).state, CheckState::None);
    }

    #[test]
    fn summary_rendering() {
        let main = || Head::Branch("main".into());
        assert_eq!(status(main(), None, None).summary(), "nterm  main");
        assert_eq!(
            status(main(), Some(12), Some(Checks::from_counts(4, 0, 0))).summary(),
            "nterm  main  #12 ✓"
        );
        assert_eq!(
            status(main(), Some(12), Some(Checks::from_counts(4, 2, 1))).summary(),
            "nterm  main  #12 ✗ 2 failing"
        );
        assert_eq!(
            status(main(), None, Some(Checks::from_counts(1, 0, 3))).summary(),
            "nterm  main  ● 3 running"
        );
        assert_eq!(
            status(
                Head::Detached("a1b2c3d".into()),
                None,
                Some(Checks::default())
            )
            .summary(),
            "nterm  a1b2c3d"
        );
        let mut draft = status(main(), Some(7), None);
        draft.pr.as_mut().unwrap().draft = true;
        assert_eq!(draft.summary(), "nterm  main  #7 draft");
    }
}
