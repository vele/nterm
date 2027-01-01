//! agent-32 instances for the side panel: status, CPU, memory and disk, the
//! jobs and agents running on each, and the workspace's balance.
//!
//! The API key is `A32_API_KEY` (with `A32_URL`) from nterm's environment, else
//! from the a32 CLI's env file (`~/.config/a32/env`, also in WSL homes). Only
//! passive endpoints are polled (`/usage`, `/jobs`, `/diagnostics/sandbox`):
//! watching never wakes an instance or keeps it awake.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use nterm_git::actions::parse_time;
use serde_json::Value;

const DEFAULT_URL: &str = "https://app.a32.es";
const EVERY: Duration = Duration::from_secs(10);
const REFUSED: &str = "agent-32 refused the API key (401)";

#[derive(Debug, Clone, PartialEq)]
pub struct Instance {
    pub id: String,
    pub name: String,
    pub plan: String,
    /// running, stopped, starting, … ("asleep" when sleeping).
    pub status: String,
    pub message: String,
    pub suspended: bool,
    /// Micro-cents per hour.
    pub hourly_uc: f64,
    pub last_active: Option<SystemTime>,
    pub url: String,
    /// Cores used / available.
    pub cpu: Option<(f64, f64)>,
    /// Bytes used / limit.
    pub memory: Option<(f64, f64)>,
    /// Bytes free / in all, on the volume with the home folder.
    pub disk: Option<(f64, f64)>,
    pub jobs: Vec<Job>,
}

impl Instance {
    pub fn running(&self) -> bool {
        self.status == "running"
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub id: String,
    /// "claude", "codex", or "exec".
    pub kind: String,
    /// The command; for an agent, the queued task's name, else the folder
    /// it works in (the prompt goes in on stdin).
    pub what: String,
    pub cwd: String,
    /// An agent's --model.
    pub model: Option<String>,
    pub started_at: Option<SystemTime>,
}

#[derive(Debug, Clone, Default)]
pub struct Fleet {
    pub instances: Vec<Instance>,
    pub workspace: Option<String>,
    /// Formatted, e.g. "€12.40"; None when billing is off or free.
    pub balance: Option<String>,
    pub spend: Option<String>,
    pub error: Option<String>,
    pub fetched_at: Option<SystemTime>,
    pub busy: bool,
    pub note: Option<String>,
    /// The control plane's URL, for links.
    pub base: String,
}

/// The API's address and key.
#[derive(Clone)]
pub struct Login {
    pub url: String,
    pub key: String,
}

/// The login in use, and the file it was read from as that was then (None: the
/// environment, which doesn't change).
struct Kept {
    login: Login,
    file: Option<(PathBuf, Option<SystemTime>)>,
}

impl Kept {
    fn current(&self) -> bool {
        self.file.as_ref().is_none_or(|(path, at)| modified(path) == *at)
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The kept login, or a new one if you asked for a refresh or its file changed: finding
/// it means looking through every WSL home, which is slow to do at each poll.
fn kept_login(kept: &mut Option<Kept>, refresh: bool, find: impl FnOnce() -> Result<Kept, String>) -> Result<Login, String> {
    match kept {
        Some(k) if !refresh && k.current() => Ok(k.login.clone()),
        _ => {
            *kept = None;
            Ok(kept.insert(find()?).login.clone())
        }
    }
}

enum Msg {
    Refresh,
    Lifecycle { id: String, verb: &'static str },
}

pub struct A32Watcher {
    shared: Arc<Mutex<(Fleet, bool)>>,
    tx: Sender<Msg>,
    distros: Vec<String>,
    url: String,
}

impl A32Watcher {
    /// `url` overrides the control plane's address ("" = A32_URL or the default).
    pub fn new(distros: Vec<String>, url: String, notify: impl Fn() + Send + 'static) -> Self {
        let shared = Arc::new(Mutex::new((Fleet::default(), false)));
        let (tx, rx) = channel();
        let (s, d, u) = (shared.clone(), distros.clone(), url.clone());
        std::thread::Builder::new().name("agent-32".into()).spawn(move || poll(&s, &rx, || login(&d, &u), notify)).ok();
        Self { shared, tx, distros, url }
    }

    pub fn get(&self) -> Fleet {
        self.shared.lock().map(|s| s.0.clone()).unwrap_or_default()
    }

    /// Poll only while the panel shows.
    pub fn set_active(&self, active: bool) {
        let Ok(mut s) = self.shared.lock() else { return };
        if s.1 != active {
            s.1 = active;
            if active {
                let _ = self.tx.send(Msg::Refresh);
            }
        }
    }

    pub fn refresh(&self) {
        let _ = self.tx.send(Msg::Refresh);
    }

    /// start, stop, restart or wake.
    pub fn lifecycle(&self, id: String, verb: &'static str) {
        let _ = self.tx.send(Msg::Lifecycle { id, verb });
    }

    pub fn login(&self) -> Result<Login, String> {
        login(&self.distros, &self.url).map(|k| k.login)
    }
}

fn poll(shared: &Mutex<(Fleet, bool)>, rx: &Receiver<Msg>, find: impl Fn() -> Result<Kept, String>, notify: impl Fn()) {
    let mut wait = EVERY;
    let mut kept = None;
    loop {
        let msg = match rx.recv_timeout(wait) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if !shared.lock().is_ok_and(|s| s.1) && !matches!(msg, Some(Msg::Lifecycle { .. })) {
            wait = Duration::from_secs(3600);
            continue;
        }
        wait = EVERY;
        if let Ok(mut s) = shared.lock() {
            s.0.busy = true;
        }
        notify();
        let login = kept_login(&mut kept, matches!(msg, Some(Msg::Refresh)), &find);
        if let (Some(Msg::Lifecycle { id, verb }), Ok(l)) = (&msg, &login) {
            let note = match nterm_git::http::request("POST", &format!("{}/v1/instances/{id}/{verb}", l.url), &[("Authorization", &format!("Bearer {}", l.key))], None) {
                Ok((200..=299, _)) => format!("{verb}: {id}"),
                Ok((s, body)) => format!("{verb} failed: {}", error_text(s, &body)),
                Err(e) => format!("{verb} failed: {e}"),
            };
            if let Ok(mut s) = shared.lock() {
                s.0.note = Some(note);
            }
            notify();
        }
        let fetched = login.and_then(|l| fetch(&l));
        if fetched.as_ref().is_err_and(|e| e == REFUSED) {
            kept = None;
        }
        if let Ok(mut s) = shared.lock() {
            let note = s.0.note.take();
            match fetched {
                Ok(mut f) => {
                    keep_disks(&mut f.instances, &s.0.instances);
                    s.0 = Fleet { note, ..f };
                }
                Err(e) => {
                    s.0.error = Some(e);
                    s.0.busy = false;
                    s.0.note = note;
                }
            }
        }
        notify();
    }
}

fn error_text(status: u16, body: &Value) -> String {
    body["error"].as_str().map_or_else(|| format!("HTTP {status}"), str::to_string)
}

fn fetch(l: &Login) -> Result<Fleet, String> {
    let auth = format!("Bearer {}", l.key);
    let get = |path: &str| -> Result<Value, String> {
        match nterm_git::http::request("GET", &format!("{}{path}", l.url), &[("Authorization", &auth)], None)? {
            (200..=299, v) => Ok(v),
            (401, _) => Err(REFUSED.into()),
            (s, v) => Err(format!("agent-32: {}", error_text(s, &v))),
        }
    };
    let list = get("/v1/instances")?;
    let mut fleet = Fleet { base: l.url.clone(), fetched_at: Some(SystemTime::now()), ..Fleet::default() };
    if let Ok(b) = get("/v1/billing") {
        fleet.workspace = b["workspace_name"].as_str().map(str::to_string);
        let currency = b["currency"].as_str().unwrap_or("eur");
        if b["billing_enabled"].as_bool() == Some(true) && b["free"].as_bool() != Some(true) {
            fleet.balance = b["balance_uc"].as_f64().map(|v| money(v, 2, currency));
            fleet.spend = b["burn_hourly_uc"].as_f64().filter(|v| *v > 0.0).map(|v| format!("{}/h", money(v, 3, currency)));
        }
    }
    let list = list["instances"].as_array().map(Vec::as_slice).unwrap_or_default();
    // Several at a time: each takes a second or two to answer everything.
    for some in list.chunks(8) {
        std::thread::scope(|scope| {
            let asked: Vec<_> = some.iter().map(|i| scope.spawn(|| instance(i, &get))).collect();
            fleet.instances.extend(asked.into_iter().filter_map(|a| a.join().ok()));
        });
    }
    Ok(fleet)
}

/// An instance from the list, and if it runs, what it says about itself.
fn instance(i: &Value, get: &impl Fn(&str) -> Result<Value, String>) -> Instance {
    let s = |k: &str| i[k].as_str().unwrap_or_default().to_string();
    let mut inst = Instance {
        id: s("id"),
        name: s("name"),
        plan: s("plan"),
        status: if i["sleeping"].as_bool() == Some(true) { "asleep".into() } else { s("status") },
        message: s("status_message"),
        suspended: i["suspended"].as_bool() == Some(true),
        hourly_uc: i["hourly_uc"].as_f64().unwrap_or(0.0),
        last_active: i["last_active_at"].as_str().and_then(parse_time),
        url: s("url"),
        cpu: None,
        memory: None,
        disk: None,
        jobs: Vec::new(),
    };
    if inst.running() {
        let base = format!("/v1/instances/{}", inst.id);
        if let Ok(u) = get(&format!("{base}/usage")) {
            inst.cpu = u["cpu"]["cores"].as_f64().zip(u["cpu"]["limit_cores"].as_f64());
            inst.memory = u["memory"]["used_bytes"].as_f64().zip(u["memory"]["limit_bytes"].as_f64());
        }
        // `/status` has the disk too, in a hundred times the bytes.
        if let Ok(d) = get(&format!("{base}/diagnostics/sandbox")) {
            inst.disk = disk(&d);
        }
        if let Ok(j) = get(&format!("{base}/jobs?limit=40")) {
            inst.jobs = j["jobs"].as_array().into_iter().flatten().filter(|j| j["status"] == "running").map(job).collect();
        }
    }
    inst
}

/// Free and total bytes of the volume that stays when the instance restarts.
fn disk(sandbox: &Value) -> Option<(f64, f64)> {
    let d = sandbox["disks"].as_array()?.iter().find(|d| d["persistent"] == true)?;
    d["free_bytes"].as_f64().zip(d["total_bytes"].as_f64())
}

/// What's on a disk stays as it was while its instance sleeps or restarts.
fn keep_disks(new: &mut [Instance], old: &[Instance]) {
    for i in new.iter_mut().filter(|i| i.disk.is_none()) {
        i.disk = old.iter().find(|o| o.id == i.id).and_then(|o| o.disk);
    }
}

fn job(j: &Value) -> Job {
    let argv: Vec<&str> = j["command"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let kind = j["agent"].as_str().filter(|a| !a.is_empty()).unwrap_or("exec").to_string();
    let cwd = j["cwd"].as_str().unwrap_or_default().to_string();
    let model = argv.iter().position(|a| *a == "--model" || *a == "-m").and_then(|i| argv.get(i + 1)).map(|m| m.trim_start_matches("claude-").to_string());
    let what = if kind == "exec" {
        // A shell command is what bash -c runs.
        match argv.as_slice() {
            [.., flag, cmd] if flag.starts_with('-') && flag.ends_with('c') => cmd.to_string(),
            all => all.join(" "),
        }
    } else if let Some(title) = j["task"]["title"].as_str().filter(|t| !t.trim().is_empty()) {
        // A run the a32 task queue started: the task's name.
        title.to_string()
    } else {
        cwd.trim_end_matches('/').rsplit('/').next().unwrap_or_default().to_string()
    };
    let what = what.lines().find(|l| !l.trim().is_empty()).unwrap_or_default().trim().to_string();
    Job { id: j["id"].as_str().unwrap_or_default().to_string(), kind, what, cwd, model, started_at: j["started_at"].as_str().and_then(parse_time) }
}

fn money(uc: f64, digits: usize, currency: &str) -> String {
    let v = uc / 100_000_000.0;
    let sym = match currency {
        "eur" => "€",
        "usd" => "$",
        "gbp" => "£",
        _ => "",
    };
    if sym.is_empty() { format!("{v:.digits$} {}", currency.to_uppercase()) } else { format!("{sym}{v:.digits$}") }
}

/// The API key and URL: nterm's environment, else the a32 CLI's env file.
fn login(distros: &[String], url: &str) -> Result<Kept, String> {
    let mut key = std::env::var("A32_API_KEY").ok().filter(|k| !k.trim().is_empty());
    let mut env_url = std::env::var("A32_URL").ok().filter(|k| !k.trim().is_empty());
    let mut file = None;
    if key.is_none() {
        for path in env_files(distros) {
            let at = modified(&path);
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            let vars = parse_env(&text);
            if let Some(k) = vars.iter().find(|(k, _)| k == "A32_API_KEY") {
                key = Some(k.1.clone());
                env_url = env_url.or_else(|| vars.iter().find(|(k, _)| k == "A32_URL").map(|v| v.1.clone()));
                file = Some((path, at));
                break;
            }
        }
    }
    let key = key.ok_or("No agent-32 API key: set A32_API_KEY, or put it in ~/.config/a32/env")?;
    let url = Some(url.to_string()).filter(|u| !u.is_empty()).or(env_url).unwrap_or_else(|| DEFAULT_URL.into());
    Ok(Kept { login: Login { url: url.trim_end_matches('/').to_string(), key: key.trim().to_string() }, file })
}

fn env_files(distros: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(dir) = dirs::config_dir() {
        out.push(dir.join("a32").join("env"));
    }
    if let Some(home) = dirs::home_dir() {
        out.push(home.join(".config").join("a32").join("env"));
    }
    if cfg!(windows) {
        for d in distros {
            let root = PathBuf::from(format!(r"\\wsl.localhost\{d}"));
            for home in std::fs::read_dir(root.join("home")).into_iter().flatten().flatten() {
                out.push(home.path().join(".config").join("a32").join("env"));
            }
        }
    }
    out
}

/// `KEY=value` lines, with `export` and quotes allowed.
pub fn parse_env(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            let l = l.strip_prefix("export ").unwrap_or(l);
            let (k, v) = l.split_once('=')?;
            if k.is_empty() || k.starts_with('#') {
                return None;
            }
            let v = v.trim();
            let v = v.strip_prefix('"').and_then(|v| v.strip_suffix('"')).or_else(|| v.strip_prefix('\'').and_then(|v| v.strip_suffix('\''))).unwrap_or(v);
            Some((k.trim().to_string(), v.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// cargo test -p nterm live_a32 -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_a32() {
        let f = fetch(&login(&[], "").unwrap().login).unwrap();
        println!("workspace {:?} balance {:?}", f.workspace, f.balance);
        for i in &f.instances {
            println!("{} {} {} cpu {:?} disk {:?} jobs {}", i.name, i.plan, i.status, i.cpu, i.disk, i.jobs.len());
            for j in i.jobs.iter().filter(|j| j.kind != "exec").take(3) {
                println!("   {} {:.60} in {}", j.kind, j.what, j.cwd);
            }
        }
    }

    #[test]
    fn the_login_is_kept_until_something_changes() {
        let dir = std::env::temp_dir().join(format!("nterm-a32-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("env");
        std::fs::write(&path, "A32_API_KEY=x").unwrap();
        let reads = std::cell::Cell::new(0);
        let find = || {
            reads.set(reads.get() + 1);
            Ok(Kept { login: Login { url: "https://x".into(), key: format!("k{}", reads.get()) }, file: Some((path.clone(), modified(&path))) })
        };
        let mut kept = None;
        let mut key = |refresh| kept_login(&mut kept, refresh, find).map(|l| l.key);
        assert_eq!(key(false).as_deref(), Ok("k1"));
        assert_eq!(key(false).as_deref(), Ok("k1"), "polling doesn't read it again");
        assert_eq!(key(true).as_deref(), Ok("k2"), "refreshing does");
        // A new key, however soon after the old one it was written.
        let later = SystemTime::now() + Duration::from_secs(60);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
        assert_eq!(key(false).as_deref(), Ok("k3"));
        assert_eq!(key(false).as_deref(), Ok("k3"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(key(false).as_deref(), Ok("k4"), "the file is gone");
        // Nothing found: no old key lingers.
        assert!(kept_login(&mut kept, true, || Err("no key".into())).is_err());
        assert!(kept.is_none());
    }

    /// A refused key is looked up again at the next poll; one that works isn't.
    #[test]
    fn a_refused_key_is_not_kept() {
        use std::io::{BufRead, BufReader, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        // Refuses the first key, and has no instances for the others.
        std::thread::spawn(move || {
            for stream in server.incoming() {
                let mut stream = stream.unwrap();
                let head: Vec<String> = BufReader::new(stream.try_clone().unwrap()).lines().map_while(Result::ok).take_while(|l| !l.is_empty()).collect();
                let status = if head.iter().any(|l| l.ends_with("Bearer k1")) { "401 Unauthorized" } else { "200 OK" };
                write!(stream, "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{{}}").unwrap();
            }
        });
        let shared = Arc::new(Mutex::new((Fleet::default(), true)));
        let reads = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let (tx, rx) = channel();
        let (s, n) = (shared.clone(), reads.clone());
        let poller = std::thread::spawn(move || {
            let find = || {
                let n = n.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                Ok(Kept { login: Login { url: url.clone(), key: format!("k{n}") }, file: None })
            };
            poll(&s, &rx, find, || {});
        });
        for _ in 0..4 {
            tx.send(Msg::Lifecycle { id: "i".into(), verb: "wake" }).unwrap();
        }
        // It answers what was sent, then notices there's nobody left to ask.
        drop(tx);
        poller.join().unwrap();
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert_eq!(shared.lock().unwrap().0.error, None);
    }

    /// Every instance in the list's order with its own figures; one that sleeps isn't
    /// asked, and keeps the disk it had.
    #[test]
    fn instances_say_how_full_their_disk_is() {
        use std::io::{BufRead, BufReader, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        std::thread::spawn(move || {
            for stream in server.incoming() {
                let mut stream = stream.unwrap();
                let head: Vec<String> = BufReader::new(stream.try_clone().unwrap()).lines().map_while(Result::ok).take_while(|l| !l.is_empty()).collect();
                let path = head[0].split(' ').nth(1).unwrap().to_string();
                let body = if path == "/v1/instances" {
                    let list: Vec<Value> = (0..12).map(|n| serde_json::json!({"id": format!("i{n}"), "status": "running", "sleeping": n == 5})).collect();
                    serde_json::json!({ "instances": list })
                } else if let Some(n) = path.strip_prefix("/v1/instances/i").and_then(|p| p.strip_suffix("/diagnostics/sandbox")) {
                    let free: u64 = n.parse().unwrap();
                    serde_json::json!({"disks": [{"path": "/tmp", "total_bytes": 1, "free_bytes": 1, "persistent": false}, {"path": "/home/agent", "total_bytes": 100, "free_bytes": free, "persistent": true}]})
                } else {
                    serde_json::json!({})
                };
                log.lock().unwrap().push(path);
                let body = body.to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let mut fleet = fetch(&Login { url, key: "k".into() }).unwrap();
        let disks: Vec<_> = fleet.instances.iter().map(|i| (i.id.clone(), i.disk)).collect();
        let want: Vec<_> = (0..12).map(|n| (format!("i{n}"), (n != 5).then_some((f64::from(n), 100.0)))).collect();
        assert_eq!(disks, want);
        assert!(!asked.lock().unwrap().iter().any(|p| p.contains("/i5/")), "asleep");

        let mut before = fleet.instances.clone();
        before[5].disk = Some((42.0, 100.0));
        before[6].disk = Some((1.0, 100.0));
        keep_disks(&mut fleet.instances, &before);
        assert_eq!(fleet.instances[5].disk, Some((42.0, 100.0)));
        assert_eq!(fleet.instances[6].disk, Some((6.0, 100.0)), "a new figure wins");
        assert_eq!(disk(&serde_json::json!({"state": "unsupported"})), None);
    }

    #[test]
    fn env_files_parse() {
        let v = parse_env("# a32\nexport A32_URL=\"https://x\"\nA32_API_KEY='a32_k'\n\nBAD\n");
        assert_eq!(v, [("A32_URL".to_string(), "https://x".to_string()), ("A32_API_KEY".to_string(), "a32_k".to_string())]);
    }

    #[test]
    fn jobs_say_what_they_run() {
        let agent = serde_json::json!({"id":"j1","agent":"claude","command":["claude","-p","--model","claude-opus-5-5","--autocompact","200000"],"cwd":"/home/agent/src/go-risk_2277","status":"running"});
        assert_eq!(job(&agent).what, "go-risk_2277");
        assert_eq!(job(&agent).model.as_deref(), Some("opus-5-5"));
        assert_eq!(job(&agent).kind, "claude");
        let queued = serde_json::json!({"id":"j3","agent":"claude","command":["claude","-p"],"cwd":"/home/agent/workspace","status":"running","task":{"id":"t1","title":"Fix the login bug"}});
        assert_eq!(job(&queued).what, "Fix the login bug");
        let exec = serde_json::json!({"id":"j2","kind":"exec","command":["bash","-lc","make test"],"status":"running"});
        assert_eq!((job(&exec).kind.as_str(), job(&exec).what.as_str()), ("exec", "make test"));
        assert_eq!(money(512_345_678.0, 2, "eur"), "€5.12");
    }
}
