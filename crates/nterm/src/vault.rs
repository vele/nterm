//! Secrets for the side panel: HashiCorp Vault (KV v1 and v2, over its HTTP
//! API: no vault CLI needed) and LastPass (through the lpass CLI, in WSL on
//! Windows).
//!
//! Values are fetched on demand, held in memory only, and never shown: the
//! panel offers to copy them (cleared from the clipboard after 30 s) or to
//! open a tab with one as an environment variable. Every value nterm fetched
//! is masked wherever it appears in a pane, and kept out of history logs.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

/// A Vault directory listing or an opened secret.
#[derive(Debug, Clone, Default)]
pub struct VaultView {
    pub addr: Option<String>,
    /// Token holder and time left, from lookup-self.
    pub identity: Option<String>,
    /// No token, or Vault refused it.
    pub needs_login: bool,
    pub error: Option<String>,
    /// Where we are: "" lists the KV mounts, "secret/app/" a folder.
    pub path: String,
    /// Folder entries ("dir/" for folders).
    pub keys: Vec<String>,
    /// The opened secret: its path and its fields' names (values stay in `values`).
    pub open: Option<(String, Vec<String>)>,
}

#[derive(Debug, Clone, Default)]
pub struct LastPassView {
    /// lpass found: None until checked.
    pub installed: Option<bool>,
    pub logged_in: bool,
    pub error: Option<String>,
    /// (id, name, folder).
    pub entries: Vec<(String, String, String)>,
    /// The folder shown open.
    pub folder: Option<String>,
    /// The entry whose buttons show.
    pub selected: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Secrets {
    pub vault: VaultView,
    pub lastpass: LastPassView,
    pub busy: bool,
}

/// What to do with a value once it's fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Use {
    Copy,
    /// Open a tab with it in this environment variable.
    Env(String),
}

/// Which value: a Vault field, or a LastPass entry's password or username.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Which {
    Vault { path: String, field: String },
    LastPass { id: String, field: &'static str },
}

impl Which {
    /// A variable name to suggest: DB_PASSWORD for secret/app/db's password.
    pub fn env_name(&self, lpass_name: Option<&str>) -> String {
        let raw = match self {
            Which::Vault { path, field } => {
                let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
                if field.eq_ignore_ascii_case(last) { field.clone() } else { format!("{last}_{field}") }
            }
            Which::LastPass { field, .. } => format!("{}_{field}", lpass_name.unwrap_or("secret")),
        };
        let mut out: String = raw.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
        while out.contains("__") {
            out = out.replace("__", "_");
        }
        let out = out.trim_matches('_').to_string();
        if out.starts_with(|c: char| c.is_ascii_digit()) || out.is_empty() { format!("S_{out}") } else { out }
    }
}

/// A fetched value on its way to the clipboard or a tab.
pub struct Delivery {
    pub value: String,
    pub how: Use,
    pub label: String,
}

enum Msg {
    Open(String),
    Login(String),
    LastPassList,
    Folder(Option<String>),
    Select(Option<String>),
    Fetch(Which, Use),
}

pub struct SecretsWatcher {
    shared: Arc<Mutex<Shared>>,
    tx: Sender<Msg>,
}

#[derive(Default)]
struct Shared {
    view: Secrets,
    /// The opened Vault secret's values.
    values: Vec<(String, String)>,
    delivery: Option<Result<Delivery, String>>,
    active: bool,
    /// Values fetched since the app last asked, to mask on screen.
    seen: Vec<String>,
}

impl SecretsWatcher {
    /// `addr` is the configured Vault address ("" = VAULT_ADDR).
    pub fn new(addr: String, notify: impl Fn() + Send + 'static) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (tx, rx) = channel();
        let s = shared.clone();
        std::thread::Builder::new().name("secrets".into()).spawn(move || work(&s, &rx, &addr, notify)).ok();
        Self { shared, tx }
    }

    pub fn get(&self) -> Secrets {
        self.shared.lock().map(|s| s.view.clone()).unwrap_or_default()
    }

    /// Load the first time the panel shows.
    pub fn set_active(&self, active: bool) {
        let Ok(mut s) = self.shared.lock() else { return };
        if active && !s.active {
            let path = s.view.vault.path.clone();
            let _ = self.tx.send(Msg::Open(path));
            let _ = self.tx.send(Msg::LastPassList);
        }
        s.active = active;
    }

    pub fn refresh(&self) {
        let path = self.shared.lock().map(|s| s.view.vault.path.clone()).unwrap_or_default();
        let _ = self.tx.send(Msg::Open(path));
        let _ = self.tx.send(Msg::LastPassList);
    }

    /// A Vault folder ("…/") or secret.
    pub fn open(&self, path: String) {
        let _ = self.tx.send(Msg::Open(path));
    }

    /// Save a Vault token (to ~/.vault-token, as `vault login` does) and use it.
    pub fn login(&self, token: String) {
        let _ = self.tx.send(Msg::Login(token));
    }

    pub fn folder(&self, f: Option<String>) {
        let _ = self.tx.send(Msg::Folder(f));
    }

    pub fn select(&self, id: Option<String>) {
        let _ = self.tx.send(Msg::Select(id));
    }

    pub fn fetch(&self, which: Which, how: Use) {
        let _ = self.tx.send(Msg::Fetch(which, how));
    }

    /// A value fetched for [`SecretsWatcher::fetch`], once.
    pub fn take_delivery(&self) -> Option<Result<Delivery, String>> {
        self.shared.lock().ok()?.delivery.take()
    }

    /// Values fetched since the last call: the app masks them on screen.
    pub fn take_seen(&self) -> Vec<String> {
        self.shared.lock().map(|mut s| std::mem::take(&mut s.seen)).unwrap_or_default()
    }

    /// The name of a LastPass entry, for suggesting variable names.
    pub fn lastpass_name(&self, id: &str) -> Option<String> {
        let s = self.shared.lock().ok()?;
        s.view.lastpass.entries.iter().find(|e| e.0 == id).map(|e| e.1.clone())
    }
}

fn work(shared: &Mutex<Shared>, rx: &Receiver<Msg>, addr: &str, notify: impl Fn()) {
    let mut mounts: Vec<(String, bool)> = Vec::new();
    while let Ok(msg) = rx.recv() {
        set(shared, |s| s.view.busy = true);
        notify();
        match msg {
            Msg::Login(token) => {
                if let Some(path) = token_file() {
                    if let Err(e) = std::fs::write(&path, token.trim()) {
                        set(shared, |s| s.view.vault.error = Some(format!("couldn't save the token: {e}")));
                    }
                    restrict(&path);
                }
                mounts.clear();
                vault_open(shared, addr, "", &mut mounts);
            }
            Msg::Open(path) => vault_open(shared, addr, &path, &mut mounts),
            Msg::LastPassList => lastpass_list(shared),
            Msg::Folder(f) => set(shared, |s| {
                s.view.lastpass.folder = f;
                s.view.lastpass.selected = None;
            }),
            Msg::Select(id) => set(shared, |s| s.view.lastpass.selected = id),
            Msg::Fetch(which, how) => {
                let result = match &which {
                    Which::Vault { path, field } => shared
                        .lock()
                        .ok()
                        .filter(|s| s.view.vault.open.as_ref().is_some_and(|(p, _)| p == path))
                        .and_then(|s| s.values.iter().find(|(k, _)| k == field).map(|(_, v)| v.clone()))
                        .ok_or_else(|| "open the secret again".to_string())
                        .map(|v| (v, format!("{path} · {field}"))),
                    Which::LastPass { id, field } => {
                        let name = shared.lock().ok().and_then(|s| s.view.lastpass.entries.iter().find(|e| e.0 == *id).map(|e| e.1.clone())).unwrap_or_default();
                        lpass(&["show", "--sync=no", &format!("--{field}"), id]).map(|v| (v.trim_end_matches(['\r', '\n']).to_string(), format!("{name} · {field}")))
                    }
                };
                let result = result.and_then(|(value, label)| if value.is_empty() { Err(format!("{label} is empty")) } else { Ok(Delivery { value, how, label }) });
                if let Ok(d) = &result {
                    nterm_term::history::redact(&d.value);
                }
                set(shared, |s| {
                    if let Ok(d) = &result {
                        s.seen.push(d.value.clone());
                    }
                    s.delivery = Some(result);
                });
            }
        }
        set(shared, |s| s.view.busy = false);
        notify();
    }
}

fn set(shared: &Mutex<Shared>, f: impl FnOnce(&mut Shared)) {
    if let Ok(mut s) = shared.lock() {
        f(&mut s);
    }
}

// --- Vault -------------------------------------------------------------------

fn token_file() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".vault-token"))
}

/// Only the owner may read the token file (Unix; on Windows the profile folder already is).
fn restrict(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn token() -> Option<String> {
    std::env::var("VAULT_TOKEN").ok().filter(|t| !t.trim().is_empty()).or_else(|| std::fs::read_to_string(token_file()?).ok()).map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

fn vault_addr(configured: &str) -> Option<String> {
    Some(configured.to_string()).filter(|a| !a.is_empty()).or_else(|| std::env::var("VAULT_ADDR").ok()).map(|a| a.trim().trim_end_matches('/').to_string()).filter(|a| !a.is_empty())
}

/// GET (or LIST) a Vault API path.
fn vault_get(addr: &str, token: &str, path: &str) -> Result<Value, (u16, String)> {
    let mut headers = vec![("X-Vault-Token", token.to_string())];
    if let Ok(ns) = std::env::var("VAULT_NAMESPACE") {
        headers.push(("X-Vault-Namespace", ns));
    }
    let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    match nterm_git::http::request("GET", &format!("{addr}/v1/{path}"), &headers, None) {
        Ok((200..=299, v)) => Ok(v),
        Ok((status, v)) => {
            let errs: Vec<&str> = v["errors"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            Err((status, if errs.is_empty() { format!("Vault: HTTP {status}") } else { format!("Vault: {}", errs.join("; ")) }))
        }
        Err(e) => Err((0, format!("Vault unreachable: {e}"))),
    }
}

fn vault_open(shared: &Mutex<Shared>, configured: &str, path: &str, mounts: &mut Vec<(String, bool)>) {
    let Some(addr) = vault_addr(configured) else {
        set(shared, |s| s.view.vault = VaultView { error: Some("No Vault address: set VAULT_ADDR, or [panels] vault_addr".into()), ..VaultView::default() });
        return;
    };
    let Some(token) = token() else {
        set(shared, |s| s.view.vault = VaultView { addr: Some(addr.clone()), needs_login: true, ..VaultView::default() });
        return;
    };
    let mut view = VaultView { addr: Some(addr.clone()), path: path.to_string(), ..VaultView::default() };
    match vault_get(&addr, &token, "auth/token/lookup-self") {
        Ok(v) => {
            let d = &v["data"];
            let who = d["display_name"].as_str().unwrap_or("token").to_string();
            view.identity = Some(match d["ttl"].as_u64() {
                Some(0) | None => who,
                Some(ttl) => format!("{who} · {} left", crate::claude::ago(Duration::from_secs(ttl))),
            });
        }
        Err((401 | 403, _)) => {
            view.needs_login = true;
            view.error = Some("Vault refused the token: log in again".into());
            set(shared, |s| s.view.vault = view);
            return;
        }
        Err((_, e)) => {
            view.error = Some(e);
            set(shared, |s| s.view.vault = view);
            return;
        }
    }
    if mounts.is_empty() {
        match vault_get(&addr, &token, "sys/internal/ui/mounts") {
            Ok(v) => {
                for (name, m) in v["data"]["secret"].as_object().into_iter().flatten() {
                    let kind = m["type"].as_str().unwrap_or_default();
                    if kind == "kv" || kind == "generic" {
                        mounts.push((name.clone(), m["options"]["version"].as_str() == Some("2")));
                    }
                }
                mounts.sort();
            }
            Err((_, e)) => view.error = Some(e),
        }
    }
    if path.is_empty() {
        view.keys = mounts.iter().map(|(m, _)| m.clone()).collect();
        set(shared, |s| {
            s.view.vault = view;
            s.values.clear();
        });
        return;
    }
    let Some((mount, v2)) = mounts.iter().find(|(m, _)| path.starts_with(m.as_str())).cloned() else {
        view.error = Some(format!("{path} isn't in a KV mount you can see"));
        set(shared, |s| s.view.vault = view);
        return;
    };
    let rest = &path[mount.len()..];
    if path.ends_with('/') {
        let api = if v2 { format!("{mount}metadata/{rest}?list=true") } else { format!("{mount}{rest}?list=true") };
        match vault_get(&addr, &token, &api) {
            Ok(v) => view.keys = v["data"]["keys"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect(),
            Err((404, _)) => {}
            Err((_, e)) => view.error = Some(e),
        }
        set(shared, |s| {
            s.view.vault = view;
            s.values.clear();
        });
    } else {
        // A secret: list the folder it's in, and open it.
        let folder = &path[..path.rfind('/').map_or(0, |i| i + 1)];
        let api = if v2 { format!("{mount}data/{rest}") } else { format!("{mount}{rest}") };
        let values: Vec<(String, String)> = match vault_get(&addr, &token, &api) {
            Ok(v) => {
                let data = if v2 { &v["data"]["data"] } else { &v["data"] };
                data.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.as_str().map_or_else(|| v.to_string(), str::to_string))).collect()
            }
            Err((_, e)) => {
                view.error = Some(e);
                Vec::new()
            }
        };
        let list = if v2 { format!("{mount}metadata/{}?list=true", &folder[mount.len().min(folder.len())..]) } else { format!("{folder}?list=true") };
        if let Ok(v) = vault_get(&addr, &token, &list) {
            view.keys = v["data"]["keys"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
        }
        view.path = folder.to_string();
        if view.error.is_none() {
            view.open = Some((path.to_string(), values.iter().map(|(k, _)| k.clone()).collect()));
        }
        for (_, v) in &values {
            nterm_term::history::redact(v);
        }
        set(shared, |s| {
            s.view.vault = view;
            s.seen.extend(values.iter().map(|(_, v)| v.clone()));
            s.values = values;
        });
    }
}

// --- LastPass ----------------------------------------------------------------

/// Run lpass without a window or a prompt (it fails instead of asking for the
/// master password), giving up after 20 s.
fn lpass(args: &[&str]) -> Result<String, String> {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("wsl.exe");
        c.args(["-e", "env", "LPASS_DISABLE_PINENTRY=1", "lpass"]);
        c
    } else {
        let mut c = Command::new("lpass");
        c.env("LPASS_DISABLE_PINENTRY", "1");
        c
    };
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { "not installed".to_string() } else { e.to_string() })?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() > Duration::from_secs(20) => {
                let _ = child.kill();
                return Err("lpass didn't answer (it may want your master password: log in again)".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e.to_string()),
        }
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else if out.status.code() == Some(127) || stderr.contains("not found") && stderr.contains("lpass") {
        Err("not installed".into())
    } else {
        Err(if stderr.is_empty() { format!("lpass failed ({})", out.status) } else { stderr.trim_start_matches("Error: ").to_string() })
    }
}

fn lastpass_list(shared: &Mutex<Shared>) {
    let mut lp = shared.lock().map(|s| LastPassView { folder: s.view.lastpass.folder.clone(), ..LastPassView::default() }).unwrap_or_default();
    match lpass(&["status", "--quiet"]) {
        Err(e) if e == "not installed" => lp.installed = Some(false),
        Err(_) => {
            lp.installed = Some(true);
            lp.logged_in = false;
        }
        Ok(_) => {
            lp.installed = Some(true);
            lp.logged_in = true;
            match lpass(&["ls", "--sync=auto", "--format=%ai\t%an\t%ag"]) {
                Ok(text) => lp.entries = parse_ls(&text),
                Err(e) => lp.error = Some(e),
            }
        }
    }
    set(shared, |s| s.view.lastpass = lp);
}

/// `lpass ls --format=%ai\t%an\t%ag` lines; folders themselves are skipped.
fn parse_ls(text: &str) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = text
        .lines()
        .filter_map(|l| {
            let mut it = l.splitn(3, '\t');
            let (id, name, group) = (it.next()?, it.next()?, it.next().unwrap_or_default());
            (id != "0" && !name.is_empty()).then(|| (id.to_string(), name.to_string(), group.trim_end_matches('/').to_string()))
        })
        .collect();
    out.sort_by_key(|e| (e.2.to_lowercase(), e.1.to_lowercase()));
    out
}

// --- Using a value -----------------------------------------------------------

/// Copy a secret, keeping it out of Windows' clipboard history and cloud sync,
/// and clear it after 30 s unless something else was copied meanwhile.
pub fn copy_secret(value: String) -> Result<(), String> {
    let mut cb = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    #[cfg(windows)]
    {
        use arboard::SetExtWindows;
        cb.set().exclude_from_history().exclude_from_cloud().exclude_from_monitoring().text(value.clone()).map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    cb.set_text(value.clone()).map_err(|e| e.to_string())?;
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(30));
        if let Ok(mut cb) = arboard::Clipboard::new()
            && cb.get_text().is_ok_and(|t| t == value)
        {
            let _ = cb.clear();
        }
    });
    Ok(())
}

/// Where a secret appears in a pane's visible text: (line, column) of each cell to cover.
pub fn mask_cells(lines: &[Vec<(char, usize)>], wraps: &[bool], secrets: &[String]) -> Vec<(usize, usize)> {
    // The screen as one sequence, joining wrapped lines, with each char's cell.
    let mut seq: Vec<(char, Option<(usize, usize)>)> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        seq.extend(line.iter().map(|&(c, col)| (c, Some((i, col)))));
        if !wraps.get(i).copied().unwrap_or(false) {
            seq.push(('\n', None));
        }
    }
    let mut out = Vec::new();
    for s in secrets {
        let needle: Vec<char> = s.chars().collect();
        if needle.len() < 4 || needle.len() > seq.len() {
            continue;
        }
        let mut i = 0;
        while i + needle.len() <= seq.len() {
            if seq[i..i + needle.len()].iter().zip(&needle).all(|((c, _), n)| c == n) {
                out.extend(seq[i..i + needle.len()].iter().filter_map(|(_, at)| *at));
                i += needle.len();
            } else {
                i += 1;
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Against `vault server -dev` with secret/app/db, secret/github-token and kv1/legacy:
    /// VAULT_ADDR=… VAULT_TOKEN=… cargo test -p nterm live_vault -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_vault() {
        let shared = Mutex::new(Shared::default());
        let mut mounts = Vec::new();
        let view = |s: &Mutex<Shared>| s.lock().unwrap().view.vault.clone();
        vault_open(&shared, "", "", &mut mounts);
        let v = view(&shared);
        println!("{:?} {:?}", v.identity, v.keys);
        assert!(v.keys.contains(&"secret/".to_string()) && v.keys.contains(&"kv1/".to_string()), "{v:?}");
        vault_open(&shared, "", "secret/", &mut mounts);
        assert_eq!(view(&shared).keys, ["app/", "github-token"]);
        vault_open(&shared, "", "secret/app/db", &mut mounts);
        let v = view(&shared);
        assert_eq!(v.path, "secret/app/");
        assert_eq!(v.open, Some(("secret/app/db".to_string(), vec!["password".to_string(), "username".to_string()])));
        assert!(shared.lock().unwrap().values.contains(&("password".into(), "s3cr3t-pa55".into())));
        vault_open(&shared, "", "kv1/legacy", &mut mounts);
        assert_eq!(view(&shared).open.map(|o| o.1), Some(vec!["key".to_string()]));
        assert_eq!(view(&shared).keys, ["legacy"]);
    }

    #[test]
    fn env_names() {
        let v = Which::Vault { path: "secret/app/db".into(), field: "password".into() };
        assert_eq!(v.env_name(None), "DB_PASSWORD");
        let v = Which::Vault { path: "kv/github-token".into(), field: "token".into() };
        assert_eq!(v.env_name(None), "GITHUB_TOKEN_TOKEN");
        let l = Which::LastPass { id: "1".into(), field: "password" };
        assert_eq!(l.env_name(Some("AWS prod")), "AWS_PROD_PASSWORD");
    }

    #[test]
    fn lpass_ls() {
        let e = parse_ls("0\tWork\tWork/\n123\tAWS prod\tWork\n456\tgmail\t\n");
        assert_eq!(e, [("456".into(), "gmail".into(), String::new()), ("123".into(), "AWS prod".into(), "Work".into())]);
    }

    #[test]
    fn masks_secrets_across_wraps() {
        let line = |s: &str| s.chars().enumerate().map(|(i, c)| (c, i)).collect::<Vec<_>>();
        // "token=abc|def" wrapped after "abc".
        let lines = vec![line("token=abc"), line("def ok")];
        let cells = mask_cells(&lines, &[true, false], &["abcdef".to_string()]);
        assert_eq!(cells, [(0, 6), (0, 7), (0, 8), (1, 0), (1, 1), (1, 2)]);
        // Not joined across a real line break.
        assert!(mask_cells(&lines, &[false, false], &["abcdef".to_string()]).is_empty());
    }
}
