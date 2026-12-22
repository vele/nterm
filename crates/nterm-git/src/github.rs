//! Minimal blocking client for the GitHub REST API endpoints nterm needs.

use std::fmt;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use ureq::Agent;
use ureq::http::HeaderMap;
use ureq::tls::{TlsConfig, TlsProvider};

use crate::answers::Answers;
use crate::{Checks, GitHubRepo, PullRequest};

const API: &str = "https://api.github.com";
const TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait before looking for a token again after finding none.
const TOKEN_RETRY: Duration = Duration::from_secs(10 * 60);
/// Back-off after a rate-limit response that doesn't say when to retry.
const DEFAULT_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(5 * 60);

/// Why a GitHub request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApiError {
    /// 401: the token was rejected.
    Unauthorized,
    /// 403 for a reason other than rate limiting.
    Forbidden(String),
    /// 404: no such repository, or it's private and we can't see it.
    NotFound { authenticated: bool },
    /// Primary or secondary rate limit; don't retry before `until`.
    RateLimited { until: Instant },
    /// Another unexpected HTTP status.
    Status(u16),
    /// Connection, TLS or timeout failure.
    Network(String),
    /// The response wasn't the JSON we expected.
    Parse(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Unauthorized => f.write_str("GitHub rejected the token (401)"),
            ApiError::Forbidden(msg) if msg.is_empty() => f.write_str("GitHub: forbidden (403)"),
            ApiError::Forbidden(msg) => write!(f, "GitHub: forbidden (403): {msg}"),
            ApiError::NotFound {
                authenticated: false,
            } => f.write_str(
                "GitHub: not found (404); private repo? Set GITHUB_TOKEN or run `gh auth login`",
            ),
            ApiError::NotFound {
                authenticated: true,
            } => f.write_str("GitHub: not found (404), or the token lacks access"),
            ApiError::RateLimited { until } => {
                let mins = until
                    .saturating_duration_since(Instant::now())
                    .as_secs()
                    .div_ceil(60);
                write!(f, "GitHub rate limit reached; retrying in {mins} min")
            }
            ApiError::Status(code) => write!(f, "GitHub: unexpected HTTP {code}"),
            ApiError::Network(msg) => write!(f, "GitHub unreachable: {msg}"),
            ApiError::Parse(msg) => write!(f, "GitHub: unexpected response: {msg}"),
        }
    }
}

/// An open pull request plus the commit its head points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FoundPr {
    pub pr: PullRequest,
    pub head_sha: String,
}

/// Whose `gh` login a token comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Login {
    /// This system's (or `GITHUB_TOKEN`).
    Own,
    /// WSL's, on Windows.
    Wsl,
}

/// Looks up a login's token.
pub(crate) type FindToken = Box<dyn Fn(Login) -> Option<String> + Send>;

/// Blocking GitHub client holding the token and the rate-limit back-off.
pub(crate) struct GitHubClient {
    agent: Agent,
    /// Where the API is, and how to find a token for it; tests have their own.
    api: String,
    find: FindToken,
    token: Option<String>,
    /// The login `token` is from.
    login: Login,
    token_checked: Option<Instant>,
    backoff_until: Option<Instant>,
    /// What GitHub answered before, to ask again for free.
    answers: Answers,
}

impl GitHubClient {
    pub(crate) fn new() -> Self {
        let find = |login| match login {
            Login::Own => find_token(),
            Login::Wsl => wsl_gh_token(),
        };
        Self::with(API, Box::new(find))
    }

    /// A client for the API at `api`, with tokens from `find`.
    pub(crate) fn with(api: &str, find: FindToken) -> Self {
        // ring rather than aws-lc-rs because it cross-compiles to
        // x86_64-pc-windows-gnu with just mingw gcc. rustls deprecated it for
        // lacking post-quantum key exchange, which doesn't matter for polling
        // CI status.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(Arc::new(provider))
            .build();
        let agent = Agent::config_builder()
            .tls_config(tls)
            .timeout_global(Some(TIMEOUT))
            .http_status_as_error(false)
            .user_agent("nterm")
            .build()
            .into();
        Self {
            agent,
            api: api.to_owned(),
            find,
            token: None,
            login: Login::Own,
            token_checked: None,
            backoff_until: None,
            answers: Answers::default(),
        }
    }

    /// Whether a token is available, looking for one if it's time to.
    pub(crate) fn has_token(&mut self) -> bool {
        self.token().is_some()
    }

    /// Switches to WSL's `gh` token when it differs from the current one, for
    /// calls the current token isn't allowed to make. Windows only.
    pub(crate) fn use_wsl_token(&mut self) -> bool {
        match (self.find)(Login::Wsl) {
            Some(t) if self.token.as_deref() != Some(t.as_str()) => {
                self.set_token(Some(t), Login::Wsl);
                true
            }
            _ => false,
        }
    }

    /// Forgets the token, to start again from this system's login: it may have
    /// been given the access it lacked.
    pub(crate) fn forget_token(&mut self) {
        self.token_checked = None;
    }

    /// Looks the current login's token up again, in case it was replaced; keeps
    /// the one there is if that finds nothing.
    pub(crate) fn renew_token(&mut self) {
        if let Some(t) = (self.find)(self.login) {
            self.set_token(Some(t), self.login);
        }
    }

    fn set_token(&mut self, token: Option<String>, login: Login) {
        if self.token != token {
            self.answers.clear();
        }
        self.token = token;
        self.login = login;
        self.token_checked = Some(Instant::now());
    }

    /// Finds the open pull request in `repo` whose head is `head_owner:branch`.
    pub(crate) fn find_pr(
        &mut self,
        repo: &GitHubRepo,
        head_owner: &str,
        branch: &str,
    ) -> Result<Option<FoundPr>, ApiError> {
        #[derive(Deserialize)]
        struct Pull {
            number: u64,
            title: String,
            #[serde(default)]
            draft: bool,
            html_url: String,
            head: PullHead,
        }
        #[derive(Deserialize)]
        struct PullHead {
            sha: String,
        }

        let path = format!(
            "/repos/{}/{}/pulls?head={}:{}&state=open&per_page=1",
            encode(&repo.owner),
            encode(&repo.repo),
            encode(head_owner),
            encode(branch)
        );
        let pulls: Vec<Pull> = self.get_json(&path)?;
        Ok(pulls.into_iter().next().map(|p| FoundPr {
            pr: PullRequest {
                number: p.number,
                title: p.title,
                draft: p.draft,
                url: p.html_url,
            },
            head_sha: p.head.sha,
        }))
    }

    /// Summarises CI on `sha`: check runs plus legacy commit statuses.
    ///
    /// Either source may fail on its own (e.g. a fine-grained token without
    /// the Checks permission); the error is only returned if both fail.
    pub(crate) fn checks(&mut self, repo: &GitHubRepo, sha: &str) -> Result<Checks, ApiError> {
        let base = format!(
            "/repos/{}/{}/commits/{}",
            encode(&repo.owner),
            encode(&repo.repo),
            encode(sha)
        );
        let runs = self.get_json::<CheckRuns>(&format!("{base}/check-runs?per_page=100"));
        if let Err(err @ ApiError::RateLimited { .. }) = runs {
            return Err(err);
        }
        let statuses = self.get_json::<CombinedStatus>(&format!("{base}/status?per_page=100"));
        if let (Err(err), Err(_)) = (&runs, &statuses) {
            return Err(err.clone());
        }
        let mut counts = Counts::default();
        for run in runs.iter().flat_map(|r| &r.check_runs) {
            counts.add_run(run);
        }
        for status in statuses.iter().flat_map(|s| &s.statuses) {
            counts.add_status(&status.state);
        }
        Ok(Checks::from_counts(
            counts.passed,
            counts.failed,
            counts.pending,
        ))
    }

    fn token(&mut self) -> Option<&str> {
        let stale = match self.token_checked {
            None => true,
            Some(at) => self.token.is_none() && at.elapsed() >= TOKEN_RETRY,
        };
        if stale {
            let found = (self.find)(Login::Own);
            self.set_token(found, Login::Own);
        }
        self.token.as_deref()
    }

    /// GET an API path (`/repos/...`) as JSON.
    pub(crate) fn get<T: DeserializeOwned>(&mut self, path: &str) -> Result<T, ApiError> {
        self.get_json(path)
    }

    fn get_json<T: DeserializeOwned>(&mut self, path: &str) -> Result<T, ApiError> {
        self.get_json_at(path, Instant::now())
    }

    /// POST to an API path with an empty body, e.g. to re-run or cancel a workflow run.
    pub(crate) fn post(&mut self, path: &str) -> Result<(), ApiError> {
        let Some(token) = self.token().map(str::to_owned) else { return Err(ApiError::Unauthorized) };
        let mut response = self
            .agent
            .post(format!("{}{path}", self.api))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("Authorization", format!("Bearer {token}"))
            .send_empty()
            .map_err(|e| ApiError::Network(e.to_string()))?;
        let status = response.status().as_u16();
        let body = response.body_mut().read_to_string().unwrap_or_default();
        match status {
            200..=299 => Ok(()),
            401 => Err(ApiError::Unauthorized),
            403 | 409 | 422 => Err(ApiError::Forbidden(error_message(&body))),
            404 => Err(ApiError::NotFound { authenticated: true }),
            other => Err(ApiError::Status(other)),
        }
    }

    fn get_json_at<T: DeserializeOwned>(&mut self, path: &str, now: Instant) -> Result<T, ApiError> {
        if let Some(until) = self.backoff_until {
            if now < until {
                return Err(ApiError::RateLimited { until });
            }
            self.backoff_until = None;
        }
        let token = self.token().map(str::to_owned);
        let mut request = self
            .agent
            .get(format!("{}{path}", self.api))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(token) = &token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        if let Some(etag) = self.answers.ask(path, now) {
            request = request.header("If-None-Match", etag);
        }
        let mut response = request
            .call()
            .map_err(|e| ApiError::Network(e.to_string()))?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|e| ApiError::Network(e.to_string()))?;

        match status {
            304 => match self.answers.body(path) {
                Some(cached) => serde_json::from_str(cached).map_err(|e| ApiError::Parse(e.to_string())),
                None => Err(ApiError::Status(304)),
            },
            200..=299 => {
                let parsed = serde_json::from_str(&body).map_err(|e| ApiError::Parse(e.to_string()));
                match header(response.headers(), "etag") {
                    Some(etag) if parsed.is_ok() => {
                        self.answers.keep(path, etag, body, now);
                    }
                    _ => {
                        self.answers.remove(path);
                    }
                }
                parsed
            }
            401 => {
                // Look the token up again next time: it may have been refreshed.
                self.token_checked = None;
                Err(ApiError::Unauthorized)
            }
            403 | 429 if is_rate_limited(status, response.headers(), &body) => {
                let until = Instant::now() + retry_after(response.headers());
                self.backoff_until = Some(until);
                Err(ApiError::RateLimited { until })
            }
            403 => Err(ApiError::Forbidden(error_message(&body))),
            404 => Err(ApiError::NotFound {
                authenticated: token.is_some(),
            }),
            other => Err(ApiError::Status(other)),
        }
    }
}

#[derive(Deserialize)]
struct CheckRuns {
    #[serde(default)]
    check_runs: Vec<CheckRun>,
}

#[derive(Deserialize)]
struct CheckRun {
    status: String,
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct CombinedStatus {
    #[serde(default)]
    statuses: Vec<CommitStatus>,
}

#[derive(Deserialize)]
struct CommitStatus {
    state: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Counts {
    passed: u32,
    failed: u32,
    pending: u32,
}

impl Counts {
    fn add_run(&mut self, run: &CheckRun) {
        if run.status != "completed" {
            self.pending += 1;
            return;
        }
        match run.conclusion.as_deref() {
            Some("success") => self.passed += 1,
            Some("failure" | "timed_out" | "cancelled" | "action_required" | "startup_failure") => {
                self.failed += 1
            }
            // `neutral`, `skipped` and `stale` neither pass nor fail.
            _ => {}
        }
    }

    fn add_status(&mut self, state: &str) {
        match state {
            "success" => self.passed += 1,
            "failure" | "error" => self.failed += 1,
            "pending" => self.pending += 1,
            _ => {}
        }
    }
}

fn is_rate_limited(status: u16, headers: &HeaderMap, body: &str) -> bool {
    status == 429
        || header(headers, "x-ratelimit-remaining") == Some("0")
        || headers.contains_key("retry-after")
        || body.to_ascii_lowercase().contains("rate limit")
}

/// How long to back off, from `retry-after` or `x-ratelimit-reset`.
fn retry_after(headers: &HeaderMap) -> Duration {
    if let Some(secs) = header(headers, "retry-after").and_then(|v| v.parse().ok()) {
        return Duration::from_secs(secs);
    }
    if let Some(reset) = header(headers, "x-ratelimit-reset").and_then(|v| v.parse::<u64>().ok()) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        return Duration::from_secs(reset.saturating_sub(now).max(1));
    }
    DEFAULT_RATE_LIMIT_BACKOFF
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
}

/// The `message` field of a GitHub error body.
fn error_message(body: &str) -> String {
    #[derive(Deserialize)]
    struct ErrorBody {
        message: String,
    }
    serde_json::from_str::<ErrorBody>(body)
        .map(|e| e.message)
        .unwrap_or_default()
}

/// Percent-encodes everything but RFC 3986 unreserved characters.
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Finds a GitHub token: `GITHUB_TOKEN`, `GH_TOKEN`, then `gh auth token`.
fn find_token() -> Option<String> {
    let from_env = ["GITHUB_TOKEN", "GH_TOKEN"]
        .iter()
        .filter_map(|var| std::env::var(var).ok())
        .map(|t| t.trim().to_owned())
        .find(|t| !t.is_empty());
    from_env.or_else(gh_auth_token)
}

/// Asks the GitHub CLI for its token, if it's installed and logged in.
fn gh_auth_token() -> Option<String> {
    run_for_token(Command::new("gh"))
}

/// Asks the GitHub CLI inside WSL for its token. Windows and WSL keep separate
/// `gh` logins, often with different scopes.
fn wsl_gh_token() -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let mut command = Command::new("wsl.exe");
    command.args(["-e", "gh"]);
    run_for_token(command)
}

fn run_for_token(mut command: Command) -> Option<String> {
    command
        .args(["auth", "token", "--hostname", "github.com"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!token.is_empty()).then_some(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// One list is polled while each new commit is asked for once: the list stays free,
    /// also after a pause, and the commits' answers don't pile up.
    #[test]
    fn polled_paths_stay_free_and_the_others_are_forgotten() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        // Each request's path, and whether a 304 was enough.
        let requests: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
        let seen = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let lines: Vec<String> = BufReader::new(stream.try_clone().unwrap()).lines().map_while(Result::ok).take_while(|l| !l.is_empty()).collect();
                let path = lines[0].split(' ').nth(1).unwrap().to_string();
                let free = lines.iter().any(|l| l.to_lowercase() == format!("if-none-match: \"{path}\""));
                let body = if free { String::new() } else { format!("\"{path}\"") };
                // Before the answer: the client looks as soon as it has that.
                seen.lock().unwrap().push((path.clone(), free));
                let _ = write!(stream, "HTTP/1.1 {} X\r\nETag: \"{path}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", if free { 304 } else { 200 }, body.len());
            }
        });

        let mut client = GitHubClient::with(&url, Box::new(|_| None));
        let start = Instant::now();
        let mut get = |path: &str, min: u64| {
            assert_eq!(client.get_json_at::<String>(path, start + Duration::from_secs(min * 60)).unwrap(), path);
            requests.lock().unwrap().pop().unwrap()
        };
        for min in (0..300).step_by(10) {
            assert_eq!(get("/list", min), ("/list".into(), min > 0));
            assert!(!get(&format!("/commit/{min}"), min).1);
        }
        // The latest commits are still there, the first ones aren't.
        assert!(get("/commit/290", 300).1);
        assert!(!get("/commit/100", 300).1);
        // Nothing for three hours.
        assert!(get("/list", 480).1);
        assert!(!get("/commit/290", 480).1);
    }

    #[test]
    fn encodes_query_values() {
        assert_eq!(encode("feature/x"), "feature%2Fx");
        assert_eq!(encode("fix#12+más"), "fix%2312%2Bm%C3%A1s");
        assert_eq!(encode("a-b_c.d~e"), "a-b_c.d~e");
    }

    #[test]
    fn counts_check_runs_and_statuses() {
        let runs: CheckRuns = serde_json::from_str(
            r#"{"total_count": 6, "check_runs": [
                {"status": "completed", "conclusion": "success", "name": "build"},
                {"status": "completed", "conclusion": "failure"},
                {"status": "completed", "conclusion": "cancelled"},
                {"status": "completed", "conclusion": "skipped"},
                {"status": "in_progress", "conclusion": null},
                {"status": "queued"}
            ]}"#,
        )
        .unwrap();
        let statuses: CombinedStatus = serde_json::from_str(
            r#"{"state": "pending", "total_count": 3, "statuses": [
                {"state": "success", "context": "ci/a"},
                {"state": "pending", "context": "ci/b"},
                {"state": "error", "context": "ci/c"}
            ]}"#,
        )
        .unwrap();
        let mut counts = Counts::default();
        runs.check_runs.iter().for_each(|r| counts.add_run(r));
        statuses
            .statuses
            .iter()
            .for_each(|s| counts.add_status(&s.state));
        assert_eq!(
            counts,
            Counts {
                passed: 2,
                failed: 3,
                pending: 3
            }
        );
    }

    #[test]
    fn error_messages() {
        assert_eq!(
            error_message(r#"{"message": "Resource not accessible"}"#),
            "Resource not accessible"
        );
        assert_eq!(error_message("<html>"), "");
        let err = ApiError::RateLimited {
            until: Instant::now() + Duration::from_secs(90),
        };
        assert_eq!(
            err.to_string(),
            "GitHub rate limit reached; retrying in 2 min"
        );
    }

    #[test]
    fn rate_limit_detection() {
        let mut headers = HeaderMap::new();
        assert!(!is_rate_limited(
            403,
            &headers,
            r#"{"message": "Must have admin rights"}"#
        ));
        assert!(is_rate_limited(
            403,
            &headers,
            r#"{"message": "API rate limit exceeded"}"#
        ));
        assert!(is_rate_limited(429, &headers, ""));
        headers.insert("x-ratelimit-remaining", "0".parse().unwrap());
        assert!(is_rate_limited(403, &headers, ""));
        headers.insert("retry-after", "30".parse().unwrap());
        assert_eq!(retry_after(&headers), Duration::from_secs(30));
    }
}
