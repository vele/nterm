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

const URL: &str = "https://api.anthropic.com/api/oauth/usage";
const EVERY: Duration = Duration::from_secs(5 * 60);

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
}

impl Usage {
    /// The weekly limit, for the status bar.
    pub fn week(&self) -> Option<&Limit> {
        self.limits.iter().find(|l| l.label == "Week")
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
                Ok(limits) => *u = Usage { limits, fetched_at: Some(SystemTime::now()), error: None },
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
    let mut out: Vec<Limit> = [window("five_hour", "5 hours"), window("seven_day", "Week")].into_iter().flatten().collect();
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
}
