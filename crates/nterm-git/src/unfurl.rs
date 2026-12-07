//! Previews for GitHub links: hovering a pull request, issue or repository URL
//! shows its title and state, fetched in the background with the same token as
//! the status bar.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::Deserialize;

use crate::github::GitHubClient;
use crate::{CheckState, GitHubRepo};

/// What a GitHub URL points at.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GitHubLink {
    Pull { repo: GitHubRepo, number: u64 },
    Issue { repo: GitHubRepo, number: u64 },
    Repo(GitHubRepo),
}

/// A link's preview: a headline and a line of details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkInfo {
    pub title: String,
    pub detail: String,
}

/// `https://github.com/owner/repo[/pull/N | /issues/N]...`
pub fn parse_link(url: &str) -> Option<GitHubLink> {
    let rest = url.strip_prefix("https://github.com/").or_else(|| url.strip_prefix("http://github.com/"))?;
    let rest = rest.split(['?', '#']).next()?;
    let mut parts = rest.split('/').filter(|p| !p.is_empty());
    let owner = parts.next()?;
    let repo = parts.next()?.trim_end_matches(".git");
    // github.com/settings, /orgs/..., /features: not repositories.
    if ["settings", "orgs", "features", "marketplace", "notifications", "login", "about", "pricing", "sponsors"].contains(&owner) {
        return None;
    }
    let repo = GitHubRepo { owner: owner.to_string(), repo: repo.to_string() };
    match (parts.next(), parts.next().and_then(|n| n.parse::<u64>().ok())) {
        (None, _) => Some(GitHubLink::Repo(repo)),
        (Some("pull"), Some(number)) => Some(GitHubLink::Pull { repo, number }),
        (Some("issues"), Some(number)) => Some(GitHubLink::Issue { repo, number }),
        _ => None,
    }
}

/// Fetches link previews on a background thread and keeps them for the session.
#[derive(Clone)]
pub struct Unfurler {
    client: Arc<Mutex<Option<GitHubClient>>>,
    /// Finished lookups (None = failed); an entry with no value yet is in flight.
    cache: Arc<Mutex<HashMap<GitHubLink, Option<Option<LinkInfo>>>>>,
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl Unfurler {
    /// `notify` runs (on the fetching thread) when a preview arrives.
    pub fn new(notify: impl Fn() + Send + Sync + 'static) -> Self {
        Self { client: Arc::new(Mutex::new(None)), cache: Default::default(), notify: Arc::new(notify) }
    }

    /// The preview for `url`: `None` while it's being fetched or if there's none.
    /// The first call for a URL starts fetching it.
    pub fn get(&self, url: &str) -> Option<LinkInfo> {
        let link = parse_link(url)?;
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        match cache.get(&link) {
            Some(Some(info)) => return info.clone(),
            Some(None) => return None,
            None => {}
        }
        cache.insert(link.clone(), None);
        drop(cache);
        let this = self.clone();
        std::thread::Builder::new()
            .name("nterm-unfurl".into())
            .spawn(move || {
                let info = {
                    let mut client = this.client.lock().unwrap_or_else(|e| e.into_inner());
                    fetch(client.get_or_insert_with(GitHubClient::new), &link)
                };
                if let Err(e) = &info {
                    log::info!("no preview for {link:?}: {e}");
                }
                this.cache.lock().unwrap_or_else(|e| e.into_inner()).insert(link, Some(info.ok()));
                (this.notify)();
            })
            .ok();
        None
    }
}

fn fetch(client: &mut GitHubClient, link: &GitHubLink) -> Result<LinkInfo, crate::github::ApiError> {
    #[derive(Deserialize)]
    struct User {
        login: String,
    }
    match link {
        GitHubLink::Pull { repo, number } => {
            #[derive(Deserialize)]
            struct Pull {
                title: String,
                state: String,
                #[serde(default)]
                draft: bool,
                #[serde(default)]
                merged: bool,
                user: User,
                #[serde(default)]
                additions: u64,
                #[serde(default)]
                deletions: u64,
                head: Head,
            }
            #[derive(Deserialize)]
            struct Head {
                sha: String,
            }
            let p: Pull = client.get(&format!("/repos/{}/{}/pulls/{number}", repo.owner, repo.repo))?;
            let state = if p.merged {
                "Merged"
            } else if p.state == "closed" {
                "Closed"
            } else if p.draft {
                "Draft"
            } else {
                "Open"
            };
            let mut detail = format!("{state} pull request by {} · +{} −{}", p.user.login, p.additions, p.deletions);
            if state == "Open" || state == "Draft" {
                match client.checks(repo, &p.head.sha).map(|c| c.state) {
                    Ok(CheckState::Passing) => detail.push_str(" · ✓ checks pass"),
                    Ok(CheckState::Failing) => detail.push_str(" · ✗ checks fail"),
                    Ok(CheckState::Pending) => detail.push_str(" · ● checks running"),
                    _ => {}
                }
            }
            Ok(LinkInfo { title: format!("#{number} {}", p.title), detail })
        }
        GitHubLink::Issue { repo, number } => {
            #[derive(Deserialize)]
            struct Issue {
                title: String,
                state: String,
                user: User,
                #[serde(default)]
                comments: u64,
                #[serde(default)]
                pull_request: Option<serde_json::Value>,
            }
            let i: Issue = client.get(&format!("/repos/{}/{}/issues/{number}", repo.owner, repo.repo))?;
            let kind = if i.pull_request.is_some() { "pull request" } else { "issue" };
            let state = if i.state == "closed" { "Closed" } else { "Open" };
            let comments = match i.comments {
                0 => String::new(),
                1 => " · 1 comment".into(),
                n => format!(" · {n} comments"),
            };
            Ok(LinkInfo { title: format!("#{number} {}", i.title), detail: format!("{state} {kind} by {}{comments}", i.user.login) })
        }
        GitHubLink::Repo(repo) => {
            #[derive(Deserialize)]
            struct Repo {
                full_name: String,
                description: Option<String>,
                #[serde(default)]
                stargazers_count: u64,
                language: Option<String>,
                #[serde(default)]
                private: bool,
            }
            let r: Repo = client.get(&format!("/repos/{}/{}", repo.owner, repo.repo))?;
            let mut detail = vec![];
            if r.private {
                detail.push("Private".to_string());
            }
            if let Some(lang) = r.language {
                detail.push(lang);
            }
            detail.push(format!("★ {}", r.stargazers_count));
            let title = match r.description.filter(|d| !d.is_empty()) {
                Some(d) => format!("{} — {d}", r.full_name),
                None => r.full_name,
            };
            Ok(LinkInfo { title, detail: detail.join(" · ") })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_links() {
        let repo = GitHubRepo { owner: "vele".into(), repo: "nterm".into() };
        assert_eq!(parse_link("https://github.com/vele/nterm/pull/42"), Some(GitHubLink::Pull { repo: repo.clone(), number: 42 }));
        assert_eq!(parse_link("https://github.com/vele/nterm/pull/42/files#diff"), Some(GitHubLink::Pull { repo: repo.clone(), number: 42 }));
        assert_eq!(parse_link("https://github.com/vele/nterm/issues/7?x=1"), Some(GitHubLink::Issue { repo: repo.clone(), number: 7 }));
        assert_eq!(parse_link("https://github.com/vele/nterm"), Some(GitHubLink::Repo(repo.clone())));
        assert_eq!(parse_link("https://github.com/vele/nterm.git"), Some(GitHubLink::Repo(repo)));
        assert_eq!(parse_link("https://github.com/vele/nterm/actions/runs/1"), None);
        assert_eq!(parse_link("https://github.com/settings/tokens"), None);
        assert_eq!(parse_link("https://example.com/vele/nterm"), None);
    }
}
