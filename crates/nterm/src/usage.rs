//! Your Claude plan usage (the 5-hour and weekly limits), read with Claude Code's
//! own login: the freshest `.claude/.credentials.json` on Windows or in any WSL
//! distro. nterm only reads the token; it never refreshes it, since refreshing
//! rotates the token and would sign Claude Code out. When it has expired,
//! running `claude` refreshes it and usage comes back on the next poll.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local};
use nterm_claude::protocol::RateLimits;

const URL: &str = "https://api.anthropic.com/api/oauth/usage";
const EVERY: Duration = Duration::from_secs(5 * 60);
const FIVE_HOURS: &str = "5 hours";
const WEEK: &str = "Week";

/// One limit: how much of it is used and when it resets.
#[derive(Debug, Clone, PartialEq)]
pub struct Limit {
    pub label: String,
    /// 0–100.
    pub percent: f32,
    pub resets_at: Option<DateTime<Local>>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    /// The 5-hour window, then the week, then per-model weekly limits.
    pub limits: Vec<Limit>,
    pub fetched_at: Option<SystemTime>,
    /// Why there's nothing (newer than `fetched_at`), e.g. an expired login.
    pub error: Option<String>,
    /// When a Claude Code session saw the limits it replaced here, if it did
    /// (see [`Usage::with_sessions`]).
    pub seen_at: Option<SystemTime>,
}

impl Usage {
    /// Brings the 5-hour and weekly limits up to date with what running sessions
    /// saw of them, each with when that was. Their status lines have both after
    /// every response, also when nterm's own request fails.
    pub fn with_sessions(mut self, seen: impl IntoIterator<Item = (RateLimits, SystemTime)>, now: SystemTime) -> Usage {
        let fetched = self.fetched_at.unwrap_or(UNIX_EPOCH);
        let current = self.error.is_none() && now.duration_since(fetched).is_ok_and(|age| age < EVERY + Duration::from_secs(60));
        let seen: Vec<_> = seen.into_iter().filter(|(_, at)| *at > fetched).collect();
        for (i, label) in [FIVE_HOURS, WEEK].into_iter().enumerate() {
            // Within a window use only goes up, so of what several sessions saw
            // of it, the highest is the latest.
            let best = seen
                .iter()
                .filter_map(|(limits, at)| {
                    let w = if i == 0 { limits.five_hour } else { limits.seven_day }?;
                    let resets = DateTime::from_timestamp(w.resets_at? as i64, 0)?;
                    (SystemTime::from(resets) > now).then_some((resets.timestamp() / 60, w.used_percentage? as f32, resets, *at))
                })
                .max_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
            let Some((_, percent, resets, at)) = best else { continue };
            let own = self.limits.iter().position(|l| l.label == label);
            // An idle session repeats old numbers, so while nterm's own are
            // current, only more use, or a later window, is news.
            let news = own.and_then(|j| Some((self.limits[j].percent, self.limits[j].resets_at?))).is_none_or(|(p, end)| {
                let later = resets.timestamp() - end.timestamp();
                !current || later > 60 || (later > -60 && percent > p)
            });
            if !news {
                continue;
            }
            let limit = Limit { label: label.into(), percent, resets_at: Some(resets.with_timezone(&Local)) };
            match own {
                Some(j) => self.limits[j] = limit,
                None if i == 0 => self.limits.insert(0, limit),
                None => {
                    let after = self.limits.iter().position(|l| l.label == FIVE_HOURS).map_or(0, |j| j + 1);
                    self.limits.insert(after, limit);
                }
            }
            self.seen_at = self.seen_at.max(Some(at));
        }
        self
    }

    /// The weekly limit, for the status bar.
    pub fn week(&self) -> Option<&Limit> {
        self.limits.iter().find(|l| l.label == WEEK)
    }
}

pub struct UsageWatcher {
    shared: Arc<Mutex<Usage>>,
    poke: Sender<()>,
}

impl UsageWatcher {
    /// Poll in the background; `notify` runs after each update. `distros` are the
    /// WSL distros whose home directories may hold Claude Code's login.
    pub fn start(distros: Vec<String>, notify: impl Fn() + Send + 'static) -> Self {
        let shared = Arc::new(Mutex::new(Usage::default()));
        let (poke, rx) = channel();
        let s = shared.clone();
        std::thread::Builder::new()
            .name("claude-usage".into())
            .spawn(move || poll(&s, &rx, &distros, notify))
            .ok();
        Self { shared, poke }
    }

    pub fn get(&self) -> Usage {
        self.shared.lock().map(|u| u.clone()).unwrap_or_default()
    }

    /// Fetch now rather than at the next poll.
    pub fn refresh(&self) {
        let _ = self.poke.send(());
    }
}

fn poll(shared: &Mutex<Usage>, rx: &Receiver<()>, distros: &[String], notify: impl Fn()) {
    loop {
        let result = fetch(distros);
        if let Ok(mut u) = shared.lock() {
            match result {
                Ok(limits) => *u = Usage { limits, fetched_at: Some(SystemTime::now()), error: None, seen_at: None },
                Err(e) => {
                    log::info!("claude usage: {e}");
                    u.error = Some(e);
                }
            }
        }
        notify();
        // Wait for the next poll or a refresh; a closed channel means nterm is exiting.
        if let Err(std::sync::mpsc::RecvTimeoutError::Disconnected) = rx.recv_timeout(EVERY) {
            return;
        }
        while rx.try_recv().is_ok() {}
    }
}

fn fetch(distros: &[String]) -> Result<Vec<Limit>, String> {
    let token = token(distros)?;
    let auth = format!("Bearer {token}");
    let (status, body) = nterm_git::http::get_json(URL, &[("Authorization", &auth), ("anthropic-beta", "oauth-2025-04-20")])?;
    match status {
        200 => Ok(parse(&body)),
        401 | 403 => Err("Claude login expired: run claude to refresh it".into()),
        429 => Err("usage: rate limited, trying again later".into()),
        s => Err(format!("usage: HTTP {s}")),
    }
}

/// The access token from the credentials file that expires last, if it hasn't yet.
fn token(distros: &[String]) -> Result<String, String> {
    let mut best: Option<(u64, String)> = None;
    for path in candidates(distros) {
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        let oauth = &json["claudeAiOauth"];
        let (Some(tok), Some(exp)) = (oauth["accessToken"].as_str(), oauth["expiresAt"].as_u64()) else { continue };
        if best.as_ref().is_none_or(|(e, _)| exp > *e) {
            best = Some((exp, tok.to_string()));
        }
    }
    let (exp, tok) = best.ok_or("no Claude Code login found (run claude and sign in)")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    if exp <= now {
        return Err("Claude login expired: run claude to refresh it".into());
    }
    Ok(tok)
}

fn candidates(distros: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        out.push(PathBuf::from(dir).join(".credentials.json"));
    }
    if let Some(home) = dirs::home_dir() {
        out.push(home.join(".claude").join(".credentials.json"));
    }
    if cfg!(windows) {
        for d in distros {
            let root = PathBuf::from(format!(r"\\wsl.localhost\{d}"));
            out.push(root.join(r"root\.claude\.credentials.json"));
            for home in std::fs::read_dir(root.join("home")).into_iter().flatten().flatten() {
                out.push(home.path().join(".claude").join(".credentials.json"));
            }
        }
    }
    out.retain(|p: &PathBuf| Path::exists(p));
    out
}

/// The limits in the API's answer, in a fixed order.
fn parse(body: &serde_json::Value) -> Vec<Limit> {
    let when = |v: &serde_json::Value| v.as_str().and_then(|s| DateTime::parse_from_rfc3339(s).ok()).map(|d| d.with_timezone(&Local));
    let window = |key: &str, label: &str| {
        let w = &body[key];
        let pct = w["utilization_precise"].as_f64().or_else(|| w["utilization"].as_f64())?;
        Some(Limit { label: label.into(), percent: pct as f32, resets_at: when(&w["resets_at"]) })
    };
    let mut out: Vec<Limit> = [window("five_hour", FIVE_HOURS), window("seven_day", WEEK)].into_iter().flatten().collect();
    // Per-model weekly limits that are in play.
    for l in body["limits"].as_array().into_iter().flatten() {
        if l["kind"].as_str() != Some("weekly_scoped") {
            continue;
        }
        let pct = l["percent_precise"].as_f64().or_else(|| l["percent"].as_f64()).unwrap_or(0.0);
        if pct <= 0.0 && l["is_active"].as_bool() != Some(true) {
            continue;
        }
        let name = l["scope"]["model"]["display_name"].as_str().unwrap_or("model");
        out.push(Limit { label: format!("{name} week"), percent: pct as f32, resets_at: when(&l["resets_at"]) });
    }
    out
}

/// "resets in 3h 20m" or "resets Sat 21:00".
pub fn resets(at: DateTime<Local>) -> String {
    let left = at.signed_duration_since(Local::now());
    if left.num_minutes() < 0 {
        "resetting".into()
    } else if left.num_hours() < 24 {
        format!("resets in {}h {:02}m", left.num_hours(), left.num_minutes() % 60)
    } else {
        format!("resets {}", at.format("%a %H:%M"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_answer() {
        let body: serde_json::Value = serde_json::from_str(
            r#"{"five_hour":null,"seven_day":{"utilization":10.0,"utilization_precise":9.9,"resets_at":"2026-12-13T19:00:00.373556+00:00"},
                "limits":[{"kind":"weekly_all","percent":10},
                          {"kind":"weekly_scoped","percent":0,"is_active":false,"scope":{"model":{"display_name":"Fable"}}},
                          {"kind":"weekly_scoped","percent":42,"percent_precise":41.5,"is_active":true,"resets_at":"2026-12-13T19:00:00+00:00","scope":{"model":{"display_name":"Opus"}}}]}"#,
        )
        .unwrap();
        let l = parse(&body);
        assert_eq!(l.len(), 2);
        assert_eq!((l[0].label.as_str(), l[0].percent), ("Week", 9.9));
        assert!(l[0].resets_at.is_some());
        assert_eq!((l[1].label.as_str(), l[1].percent), ("Opus week", 41.5));
    }

    #[test]
    fn sessions_back_up_the_request() {
        use nterm_claude::protocol::RateWindow;
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let ago = |s: u64| now - Duration::from_secs(s);
        let own = |percent: f32, end: i64| Limit { label: WEEK.into(), percent, resets_at: DateTime::from_timestamp(end, 0).map(|d| d.with_timezone(&Local)) };
        let saw = |week: f64, end: f64| RateLimits { five_hour: None, seven_day: Some(RateWindow { used_percentage: Some(week), resets_at: Some(end) }) };
        let week = |u: &Usage| u.week().map(|l| l.percent);
        let end = 1_800_300_000;
        let fetched = Usage { limits: vec![own(40.0, end)], fetched_at: Some(ago(60)), error: None, seen_at: None };

        // Current numbers: only more use, seen later, is news.
        let u = fetched.clone().with_sessions([(saw(38.0, end as f64), ago(5)), (saw(42.0, end as f64), ago(90))], now);
        assert_eq!(u, fetched);
        let u = fetched.clone().with_sessions([(saw(42.0, end as f64), ago(5)), (saw(38.0, end as f64), ago(1))], now);
        assert_eq!((week(&u), u.seen_at), (Some(42.0), Some(ago(5))));
        // A window that has reset since.
        let u = fetched.clone().with_sessions([(saw(1.0, end as f64 + 604_800.0), ago(5))], now);
        assert_eq!(week(&u), Some(1.0));

        // The request fails: whatever a session saw since is better.
        let failed = Usage { error: Some("Claude login expired".into()), fetched_at: Some(ago(4000)), ..fetched.clone() };
        let u = failed.clone().with_sessions([(saw(38.0, end as f64), ago(5))], now);
        assert_eq!((week(&u), u.seen_at.is_some()), (Some(38.0), true));
        // But not from before a reset, and nothing means the error stays.
        assert_eq!(failed.clone().with_sessions([(saw(99.0, 1_799_999_000.0), ago(5))], now), failed);

        // Never fetched: the limits come in their usual order.
        let both = RateLimits { five_hour: Some(RateWindow { used_percentage: Some(9.0), resets_at: Some(end as f64) }), ..saw(38.0, end as f64) };
        let opus = Usage { limits: vec![Limit { label: "Opus week".into(), ..own(3.0, end) }], ..Usage::default() };
        let u = opus.with_sessions([(both, ago(5))], now);
        assert_eq!(u.limits.iter().map(|l| l.label.as_str()).collect::<Vec<_>>(), [FIVE_HOURS, WEEK, "Opus week"]);
    }
}
