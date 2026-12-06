//! Recognising GitHub remote URLs.

use crate::GitHubRepo;

/// Extracts owner and repository from a github.com remote URL.
///
/// Accepts the forms git does: `https://github.com/o/r(.git)`, with optional
/// credentials or port; scp-like `git@github.com:o/r.git`; and
/// `ssh://git@github.com[:port]/o/r.git` (also `git://` and
/// `ssh.github.com`, GitHub's SSH-over-443 host). Returns `None` for other
/// hosts and for URLs that don't name exactly `owner/repo`.
pub fn parse_github_url(url: &str) -> Option<GitHubRepo> {
    let url = url.trim();
    let (host, path) = match url.split_once("://") {
        Some((scheme, rest)) => {
            if !["https", "http", "ssh", "git", "git+ssh", "ssh+git"]
                .iter()
                .any(|s| scheme.eq_ignore_ascii_case(s))
            {
                return None;
            }
            let (authority, path) = rest.split_once('/')?;
            let host = authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host);
            let host = host.split_once(':').map_or(host, |(host, _port)| host);
            (host, path)
        }
        // scp-like syntax: `[user@]host:path`. A `/` before the `:` means a
        // local path, not a host.
        None => {
            let (authority, path) = url.split_once(':')?;
            if authority.contains('/') {
                return None;
            }
            let host = authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host);
            (host, path)
        }
    };
    if !is_github_host(host) {
        return None;
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some(GitHubRepo {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
    })
}

fn is_github_host(host: &str) -> bool {
    ["github.com", "www.github.com", "ssh.github.com"]
        .iter()
        .any(|h| host.eq_ignore_ascii_case(h))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gh(owner: &str, repo: &str) -> Option<GitHubRepo> {
        Some(GitHubRepo {
            owner: owner.into(),
            repo: repo.into(),
        })
    }

    #[test]
    fn https_urls() {
        assert_eq!(
            parse_github_url("https://github.com/vele/nterm.git"),
            gh("vele", "nterm")
        );
        assert_eq!(
            parse_github_url("https://github.com/vele/nterm"),
            gh("vele", "nterm")
        );
        assert_eq!(
            parse_github_url("https://github.com/vele/nterm/"),
            gh("vele", "nterm")
        );
        assert_eq!(
            parse_github_url("http://www.github.com/vele/nterm"),
            gh("vele", "nterm")
        );
        assert_eq!(
            parse_github_url("https://user:token@GitHub.com:443/vele/nterm.git"),
            gh("vele", "nterm")
        );
        assert_eq!(
            parse_github_url("https://github.com/vele/my.repo.git"),
            gh("vele", "my.repo")
        );
    }

    #[test]
    fn ssh_urls() {
        assert_eq!(
            parse_github_url("git@github.com:vele/nterm.git"),
            gh("vele", "nterm")
        );
        assert_eq!(
            parse_github_url("github.com:vele/nterm"),
            gh("vele", "nterm")
        );
        assert_eq!(
            parse_github_url("ssh://git@github.com/vele/nterm.git"),
            gh("vele", "nterm")
        );
        assert_eq!(
            parse_github_url("ssh://git@github.com:22/vele/nterm"),
            gh("vele", "nterm")
        );
        assert_eq!(
            parse_github_url("ssh://git@ssh.github.com:443/vele/nterm.git"),
            gh("vele", "nterm")
        );
        assert_eq!(
            parse_github_url("git://github.com/vele/nterm.git"),
            gh("vele", "nterm")
        );
    }

    #[test]
    fn rejects_non_github() {
        assert_eq!(parse_github_url("https://gitlab.com/vele/nterm.git"), None);
        assert_eq!(parse_github_url("git@bitbucket.org:vele/nterm.git"), None);
        assert_eq!(
            parse_github_url("https://github.com.evil.com/vele/nterm"),
            None
        );
        assert_eq!(parse_github_url("/home/me/repos/nterm.git"), None);
        assert_eq!(parse_github_url("./foo:bar/baz"), None);
        assert_eq!(parse_github_url("C:/repos/nterm"), None);
        assert_eq!(parse_github_url("file:///github.com/vele/nterm"), None);
        assert_eq!(parse_github_url("https://github.com/vele"), None);
        assert_eq!(
            parse_github_url("https://github.com/vele/nterm/tree/main"),
            None
        );
        assert_eq!(parse_github_url(""), None);
    }
}
