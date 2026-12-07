//! Telegram in the side panel, as your own account (MTProto, through
//! grammers: no TDLib, no native libraries).
//!
//! Logging in needs an API id and hash from my.telegram.org, then your phone
//! number, the code Telegram sends, and your 2FA password if you have one.
//! The session (it holds the account's authorization key, as good as being
//! logged in) is saved in nterm's config folder, encrypted with Windows' DPAPI
//! for your user, or readable only by you elsewhere. Nothing else is stored:
//! chats and messages are fetched while the panel shows.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use grammers_client::session::storages::MemorySession;
use grammers_client::session::types::{DcOption, PeerRef};
use grammers_client::session::Session;
use grammers_client::update::Update;
use grammers_client::{Client, SenderPool, SignInError};
use grammers_mtsender::UpdatesConfiguration;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const CHATS: usize = 40;
/// Messages fetched when a chat opens, and each time you scroll past the oldest.
const MESSAGES: usize = 50;

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Stage {
    /// No API id and hash yet.
    #[default]
    NoApp,
    Connecting,
    NeedPhone,
    NeedCode,
    NeedPassword(String),
    Ready,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Chat {
    pub key: i64,
    pub name: String,
    pub unread: i32,
    pub last: String,
    pub last_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    /// Telegram's id, increasing within a chat.
    pub id: i32,
    pub from: String,
    pub me: bool,
    pub text: String,
    pub at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct View {
    pub stage: Stage,
    pub me: Option<String>,
    pub chats: Vec<Chat>,
    /// The chat shown: its key and name.
    pub open: Option<(i64, String)>,
    /// The open chat's messages, oldest first.
    pub messages: Vec<Message>,
    /// The open chat has messages older than `messages`.
    pub more: bool,
    /// Fetching those.
    pub loading_older: bool,
    pub error: Option<String>,
    pub busy: bool,
}

impl View {
    pub fn unread(&self) -> i32 {
        self.chats.iter().map(|c| c.unread).sum()
    }
}

/// What nterm's prompt is asking for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    ApiId,
    ApiHash,
    Phone,
    Code,
    Password,
}

impl Ask {
    /// Typed text shows as dots.
    pub fn secret(self) -> bool {
        matches!(self, Ask::ApiHash | Ask::Password)
    }

    pub fn placeholder(self) -> &'static str {
        match self {
            Ask::ApiId => "Telegram API id (a number, from my.telegram.org → API development tools)…",
            Ask::ApiHash => "Telegram API hash (from the same page)…",
            Ask::Phone => "Your phone number, with the country code: +359…",
            Ask::Code => "The login code Telegram sent you…",
            Ask::Password => "Your Telegram 2FA password…",
        }
    }

    /// The palette entry that submits `text`.
    pub fn submit(self, text: &str) -> Option<(String, Input)> {
        let t = text.trim();
        if t.is_empty() {
            return None;
        }
        Some(match self {
            Ask::ApiId if t.parse::<i32>().is_err() => return None,
            Ask::ApiId => ("Use this API id".into(), Input::ApiId(t.into())),
            Ask::ApiHash => ("Use this API hash".into(), Input::ApiHash(t.into())),
            Ask::Phone => (format!("Send a login code to {t}"), Input::Phone(t.into())),
            Ask::Code => ("Log in with this code".into(), Input::Code(t.into())),
            Ask::Password => ("Log in with this password".into(), Input::Password(text.into())),
        })
    }
}

/// Text typed into nterm's prompts during login and chatting.
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    ApiId(String),
    ApiHash(String),
    Phone(String),
    Code(String),
    Password(String),
    Message(String),
}

enum Cmd {
    Input(Input),
    Open(i64),
    /// Fetch messages older than those shown.
    Older,
    Close,
    Refresh,
    LogOut,
}

pub struct TelegramWatcher {
    view: Arc<Mutex<View>>,
    tx: UnboundedSender<Cmd>,
}

impl TelegramWatcher {
    pub fn new(notify: impl Fn() + Send + Sync + 'static) -> Self {
        let view = Arc::new(Mutex::new(View::default()));
        let (tx, rx) = unbounded_channel();
        let v = view.clone();
        std::thread::Builder::new()
            .name("telegram".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
                rt.block_on(run(v, rx, Arc::new(notify)));
            })
            .ok();
        Self { view, tx }
    }

    pub fn get(&self) -> View {
        self.view.lock().map(|v| v.clone()).unwrap_or_default()
    }

    pub fn input(&self, i: Input) {
        let _ = self.tx.send(Cmd::Input(i));
    }

    pub fn open(&self, key: i64) {
        let _ = self.tx.send(Cmd::Open(key));
    }

    /// Fetch the open chat's earlier messages (once at a time).
    pub fn older(&self) {
        let start = self.view.lock().is_ok_and(|mut v| {
            let go = v.open.is_some() && v.more && !v.loading_older;
            if go {
                v.loading_older = true;
            }
            go
        });
        if start {
            let _ = self.tx.send(Cmd::Older);
        }
    }

    pub fn close(&self) {
        let _ = self.tx.send(Cmd::Close);
    }

    pub fn refresh(&self) {
        let _ = self.tx.send(Cmd::Refresh);
    }

    pub fn log_out(&self) {
        let _ = self.tx.send(Cmd::LogOut);
    }
}

type Notify = Arc<dyn Fn() + Send + Sync>;

fn set(view: &Mutex<View>, notify: &Notify, f: impl FnOnce(&mut View)) {
    if let Ok(mut v) = view.lock() {
        f(&mut v);
    }
    notify();
}

/// What's saved: the app's id and hash, and the session's datacenters with their keys.
#[derive(Serialize, Deserialize, Default)]
struct Saved {
    api_id: i32,
    api_hash: String,
    home_dc: Option<i32>,
    dcs: Vec<DcOption>,
}

fn session_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("nterm").join("telegram.session"))
}

fn load() -> Option<Saved> {
    let bytes = std::fs::read(session_path()?).ok()?;
    serde_json::from_slice(&unprotect(&bytes)?).ok()
}

fn store(saved: &Saved) {
    let Some(path) = session_path() else { return };
    let Ok(json) = serde_json::to_vec(saved) else { return };
    let Some(bytes) = protect(&json) else {
        log::warn!("telegram: couldn't protect the session; not saving it");
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::write(&path, bytes).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

/// The session's state now, to save.
fn snapshot(session: &MemorySession, api_id: i32, api_hash: &str) -> Saved {
    let dcs = (1..=5).filter_map(|id| session.dc_option(id).ok().flatten()).collect();
    Saved { api_id, api_hash: api_hash.to_string(), home_dc: session.home_dc_id().ok(), dcs }
}

async fn run(view: Arc<Mutex<View>>, mut rx: UnboundedReceiver<Cmd>, notify: Notify) {
    let mut saved = load().unwrap_or_default();
    loop {
        // Wait for an app id and hash.
        while saved.api_id == 0 || saved.api_hash.is_empty() {
            set(&view, &notify, |v| v.stage = Stage::NoApp);
            match rx.recv().await {
                None => return,
                Some(Cmd::Input(Input::ApiId(id))) => saved.api_id = id.trim().parse().unwrap_or(0),
                Some(Cmd::Input(Input::ApiHash(h))) => saved.api_hash = h.trim().to_string(),
                Some(_) => {}
            }
            if saved.api_id != 0 && !saved.api_hash.is_empty() {
                store(&saved);
            }
        }
        match session(&view, &mut rx, &notify, &mut saved).await {
            Ended::Quit => return,
            Ended::LoggedOut => {
                saved = Saved::default();
                if let Some(p) = session_path() {
                    let _ = std::fs::remove_file(p);
                }
                set(&view, &notify, |v| *v = View::default());
            }
            Ended::Failed(e) => {
                set(&view, &notify, |v| v.error = Some(e));
                // Try again on the next command (Refresh, or any input).
                if rx.recv().await.is_none() {
                    return;
                }
            }
        }
    }
}

enum Ended {
    Quit,
    LoggedOut,
    Failed(String),
}

async fn session(view: &Mutex<View>, rx: &mut UnboundedReceiver<Cmd>, notify: &Notify, saved: &mut Saved) -> Ended {
    set(view, notify, |v| {
        v.stage = Stage::Connecting;
        v.error = None;
    });
    let session = Arc::new(MemorySession::default());
    if let Some(dc) = saved.home_dc {
        let _ = session.set_home_dc_id(dc).await;
    }
    for dc in &saved.dcs {
        let _ = session.set_dc_option(dc).await;
    }
    let SenderPool { runner, updates, handle } = SenderPool::new(session.clone(), saved.api_id);
    let client = Client::new(handle.clone());
    let pool = tokio::spawn(runner.run());
    let end = |e: Ended| {
        handle.quit();
        e
    };

    let authorized = match client.is_authorized().await {
        Ok(a) => a,
        Err(e) => return end(Ended::Failed(format!("Telegram unreachable: {e}"))),
    };
    if !authorized {
        match log_in(view, rx, notify, &client, &saved.api_hash).await {
            Ok(()) => {}
            Err(e) => return end(e),
        }
    }
    *saved = snapshot(&session, saved.api_id, &saved.api_hash);
    store(saved);

    let me = client.get_me().await.ok().map(|u| u.full_name());
    let mut peers: HashMap<i64, PeerRef> = HashMap::new();
    set(view, notify, |v| {
        v.stage = Stage::Ready;
        v.me = me;
        v.busy = true;
    });
    load_chats(view, notify, &client, &mut peers).await;

    let mut stream = match client.stream_updates(updates, UpdatesConfiguration { catch_up: false }).await {
        Ok(s) => s,
        Err(e) => return end(Ended::Failed(format!("Telegram updates: {e}"))),
    };
    let mut save_tick = tokio::time::interval(Duration::from_secs(300));
    let result = loop {
        tokio::select! {
            cmd = rx.recv() => match cmd {
                None => break Ended::Quit,
                Some(Cmd::LogOut) => {
                    let _ = client.sign_out().await;
                    break Ended::LoggedOut;
                }
                Some(Cmd::Refresh) => load_chats(view, notify, &client, &mut peers).await,
                Some(Cmd::Close) => set(view, notify, |v| { v.open = None; v.messages.clear(); v.more = false; }),
                Some(Cmd::Older) => older(view, notify, &client, &peers).await,
                Some(Cmd::Open(key)) => open_chat(view, notify, &client, &peers, key).await,
                Some(Cmd::Input(Input::Message(text))) => {
                    let open = view.lock().ok().and_then(|v| v.open.clone());
                    let Some((key, _)) = open else { continue };
                    let Some(peer) = peers.get(&key).copied() else { continue };
                    match client.send_message(peer, text.as_str()).await {
                        Ok(m) => set(view, notify, |v| {
                            if !v.messages.iter().any(|x| x.id == m.id()) {
                                v.messages.push(Message { id: m.id(), from: "You".into(), me: true, text: text.clone(), at: m.date().as_second() });
                            }
                            if let Some(c) = v.chats.iter_mut().find(|c| c.key == key) {
                                c.last = format!("You: {text}");
                                c.last_at = m.date().as_second();
                            }
                            v.chats.sort_by_key(|c| std::cmp::Reverse(c.last_at));
                        }),
                        Err(e) => set(view, notify, |v| v.error = Some(format!("Not sent: {e}"))),
                    }
                }
                Some(Cmd::Input(_)) => {}
            },
            update = stream.next() => match update {
                Ok(Update::NewMessage(m)) => {
                    let key = m.peer_id().bot_api_dialog_id_unchecked();
                    if !peers.contains_key(&key)
                        && let Some(p) = m.peer()
                        && let Ok(Some(r)) = p.to_ref().await
                    {
                        peers.insert(key, r);
                    }
                    let msg = message(&m);
                    let known = view.lock().is_ok_and(|v| v.chats.iter().any(|c| c.key == key));
                    if !known {
                        load_chats(view, notify, &client, &mut peers).await;
                    }
                    let mut read = false;
                    set(view, notify, |v| {
                        let open = v.open.as_ref().is_some_and(|(k, _)| *k == key);
                        if let Some(c) = v.chats.iter_mut().find(|c| c.key == key) {
                            c.last = preview(&msg);
                            c.last_at = msg.at;
                            if !msg.me && !open {
                                c.unread += 1;
                            }
                        }
                        v.chats.sort_by_key(|c| std::cmp::Reverse(c.last_at));
                        if open && !v.messages.iter().any(|x| x.id == msg.id) {
                            v.messages.push(msg);
                            read = true;
                        }
                    });
                    if read && let Some(peer) = peers.get(&key) {
                        let _ = client.mark_as_read(*peer).await;
                    }
                }
                Ok(_) => {}
                Err(e) => break Ended::Failed(format!("Telegram disconnected: {e}")),
            },
            _ = save_tick.tick() => {
                *saved = snapshot(&session, saved.api_id, &saved.api_hash);
                store(saved);
            }
        }
    };
    let _ = stream.sync_update_state().await;
    *saved = snapshot(&session, saved.api_id, &saved.api_hash);
    if !matches!(result, Ended::LoggedOut) {
        store(saved);
    }
    handle.quit();
    let _ = pool.await;
    result
}

/// Phone, code, and 2FA password, each typed into nterm's prompt.
async fn log_in(view: &Mutex<View>, rx: &mut UnboundedReceiver<Cmd>, notify: &Notify, client: &Client, api_hash: &str) -> Result<(), Ended> {
    set(view, notify, |v| v.stage = Stage::NeedPhone);
    let mut token = None;
    let mut password = None;
    loop {
        let Some(cmd) = rx.recv().await else { return Err(Ended::Quit) };
        let input = match cmd {
            Cmd::Input(i) => i,
            Cmd::LogOut => return Err(Ended::LoggedOut),
            _ => continue,
        };
        set(view, notify, |v| {
            v.busy = true;
            v.error = None;
        });
        match input {
            Input::Phone(phone) => match client.request_login_code(phone.trim(), api_hash).await {
                Ok(t) => {
                    token = Some(t);
                    set(view, notify, |v| v.stage = Stage::NeedCode);
                }
                Err(e) => set(view, notify, |v| v.error = Some(format!("Telegram: {e}"))),
            },
            Input::Code(code) => {
                let Some(t) = token.as_ref() else { continue };
                match client.sign_in(t, code.trim()).await {
                    Ok(_) => break,
                    Err(SignInError::PasswordRequired(p)) => {
                        let hint = p.hint().unwrap_or_default().to_string();
                        password = Some(p);
                        set(view, notify, |v| v.stage = Stage::NeedPassword(hint));
                    }
                    Err(SignInError::InvalidCode) => set(view, notify, |v| v.error = Some("That code is wrong; try again.".into())),
                    Err(SignInError::SignUpRequired) => {
                        set(view, notify, |v| v.error = Some("No Telegram account has this number: sign up in the Telegram app first.".into()))
                    }
                    Err(e) => set(view, notify, |v| v.error = Some(format!("Telegram: {e}"))),
                }
            }
            Input::Password(pw) => {
                let Some(p) = password.take() else { continue };
                match client.check_password(p, pw.as_str()).await {
                    Ok(_) => break,
                    Err(e) => {
                        // A wrong password uses up the token: ask for a new code.
                        token = None;
                        set(view, notify, |v| {
                            v.stage = Stage::NeedPhone;
                            v.error = Some(format!("Telegram: {e} (log in again)"));
                        });
                    }
                }
            }
            _ => {}
        }
        set(view, notify, |v| v.busy = false);
    }
    set(view, notify, |v| v.busy = false);
    Ok(())
}

async fn load_chats(view: &Mutex<View>, notify: &Notify, client: &Client, peers: &mut HashMap<i64, PeerRef>) {
    set(view, notify, |v| v.busy = true);
    let mut chats = Vec::new();
    let mut it = client.iter_dialogs();
    let mut error = None;
    while chats.len() < CHATS {
        match it.next().await {
            Ok(Some(d)) => {
                let key = d.peer_id().bot_api_dialog_id_unchecked();
                if let Ok(Some(r)) = d.peer().to_ref().await {
                    peers.insert(key, r);
                }
                let unread = match &d.raw {
                    grammers_client::tl::enums::Dialog::Dialog(x) => x.unread_count,
                    _ => 0,
                };
                let last = d.last_message.as_ref().map(message);
                chats.push(Chat {
                    key,
                    name: name(d.peer()),
                    unread,
                    last: last.as_ref().map(preview).unwrap_or_default(),
                    last_at: last.map_or(0, |m| m.at),
                });
            }
            Ok(None) => break,
            Err(e) => {
                error = Some(format!("Telegram: {e}"));
                break;
            }
        }
    }
    set(view, notify, |v| {
        v.chats = chats;
        v.busy = false;
        v.error = error;
    });
}

async fn open_chat(view: &Mutex<View>, notify: &Notify, client: &Client, peers: &HashMap<i64, PeerRef>, key: i64) {
    let Some(peer) = peers.get(&key).copied() else { return };
    let title = view.lock().ok().and_then(|v| v.chats.iter().find(|c| c.key == key).map(|c| c.name.clone())).unwrap_or_default();
    set(view, notify, |v| {
        v.open = Some((key, title));
        v.messages.clear();
        v.more = false;
        v.loading_older = false;
        v.busy = true;
    });
    let mut out = Vec::new();
    let mut it = client.iter_messages(peer).limit(MESSAGES);
    while let Ok(Some(m)) = it.next().await {
        out.push(message(&m));
    }
    out.reverse();
    let _ = client.mark_as_read(peer).await;
    set(view, notify, |v| {
        if v.open.as_ref().is_some_and(|(k, _)| *k == key) {
            v.more = out.len() >= MESSAGES;
            v.messages = out;
        }
        if let Some(c) = v.chats.iter_mut().find(|c| c.key == key) {
            c.unread = 0;
        }
        v.busy = false;
    });
}

/// The page of messages before the oldest one shown.
async fn older(view: &Mutex<View>, notify: &Notify, client: &Client, peers: &HashMap<i64, PeerRef>) {
    let Some((key, oldest)) = view.lock().ok().and_then(|v| Some((v.open.as_ref()?.0, v.messages.first()?.id))) else {
        set(view, notify, |v| v.loading_older = false);
        return;
    };
    let Some(peer) = peers.get(&key).copied() else { return };
    let mut out = Vec::new();
    let mut it = client.iter_messages(peer).offset_id(oldest).limit(MESSAGES);
    let mut error = None;
    loop {
        match it.next().await {
            Ok(Some(m)) => out.push(message(&m)),
            Ok(None) => break,
            Err(e) => {
                error = Some(format!("Telegram: {e}"));
                break;
            }
        }
    }
    out.reverse();
    set(view, notify, |v| {
        v.loading_older = false;
        if error.is_some() {
            v.error = error;
            return;
        }
        if v.open.as_ref().is_some_and(|(k, _)| *k == key) && v.messages.first().is_some_and(|m| m.id == oldest) {
            v.more = out.len() >= MESSAGES;
            out.retain(|m| m.id < oldest);
            out.append(&mut v.messages);
            v.messages = out;
        }
    });
}

fn name(p: &grammers_client::peer::Peer) -> String {
    match p {
        grammers_client::peer::Peer::User(u) => u.full_name(),
        other => other.name().unwrap_or("(no name)").to_string(),
    }
}

fn message(m: &grammers_client::message::Message) -> Message {
    let me = m.outgoing();
    let mut text = m.text().to_string();
    if text.is_empty() {
        text = if m.photo().is_some() {
            "[photo]".into()
        } else if m.media().is_some() {
            "[media]".into()
        } else if m.action().is_some() {
            "[service message]".into()
        } else {
            String::new()
        };
    } else if m.media().is_some() {
        text = format!("[media] {text}");
    }
    let from = if me { "You".to_string() } else { m.sender().map(name).unwrap_or_default() };
    Message { id: m.id(), from, me, text, at: m.date().as_second() }
}

fn preview(m: &Message) -> String {
    let text = m.text.lines().next().unwrap_or_default();
    if m.me { format!("You: {text}") } else { text.to_string() }
}

// --- Keeping the session file private ----------------------------------------

/// Encrypt for the current Windows user (DPAPI); elsewhere the file is just 0600.
#[cfg(windows)]
fn protect(data: &[u8]) -> Option<Vec<u8>> {
    dpapi(data, true)
}

#[cfg(windows)]
fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
    dpapi(data, false)
}

#[cfg(windows)]
fn dpapi(data: &[u8], encrypt: bool) -> Option<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData};
    let input = CRYPT_INTEGER_BLOB { cbData: u32::try_from(data.len()).ok()?, pbData: data.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    // SAFETY: the blobs point at valid memory for the call; Windows allocates the
    // output, which is copied out and then freed with LocalFree.
    unsafe {
        let ok = if encrypt {
            CryptProtectData(&input, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        } else {
            CryptUnprotectData(&input, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        };
        if ok == 0 || output.pbData.is_null() {
            return None;
        }
        let out = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData as _);
        Some(out)
    }
}

#[cfg(not(windows))]
fn protect(data: &[u8]) -> Option<Vec<u8>> {
    Some(data.to_vec())
}

#[cfg(not(windows))]
fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
    Some(data.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reaches Telegram's servers with a fresh session: cargo test -p nterm live_telegram -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_telegram() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let session = Arc::new(MemorySession::default());
            let SenderPool { runner, handle, .. } = SenderPool::new(session.clone(), 1);
            let client = Client::new(handle.clone());
            let pool = tokio::spawn(runner.run());
            let r = tokio::time::timeout(Duration::from_secs(30), client.is_authorized()).await;
            println!("is_authorized: {r:?}");
            let saved = snapshot(&session, 1, "x");
            println!("home dc {:?}, keys made: {}", saved.home_dc, saved.dcs.iter().filter(|d| d.auth_key.is_some()).count());
            handle.quit();
            let _ = pool.await;
        });
    }

    #[test]
    fn saved_round_trips() {
        let session = MemorySession::default();
        let saved = snapshot(&session, 12345, "abc");
        assert_eq!(saved.dcs.len(), 5);
        let json = serde_json::to_vec(&saved).unwrap();
        let back: Saved = serde_json::from_slice(&unprotect(&protect(&json).unwrap()).unwrap()).unwrap();
        assert_eq!((back.api_id, back.api_hash.as_str(), back.dcs.len()), (12345, "abc", 5));
    }

    #[test]
    fn previews() {
        let m = Message { id: 1, from: "You".into(), me: true, text: "hi\nthere".into(), at: 0 };
        assert_eq!(preview(&m), "You: hi");
    }
}
