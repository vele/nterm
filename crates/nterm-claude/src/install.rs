//! Installs nterm's hooks into a Claude Code settings directory.
//!
//! [`install_hooks`] merges one command hook per event in [`HOOK_EVENTS`] into
//! `<claude_dir>/settings.json` and writes the hook script to
//! `<claude_dir>/nterm/nterm-hook.sh`. Everything else in the settings file
//! is kept, including the user's own hooks, and running it again changes
//! nothing. The first change backs the file up to `settings.json.nterm-backup`, and
//! each one to `settings.json.nterm-backup-last`.
//!
//! A second `PermissionRequest` hook, for `AskUserQuestion` alone, waits for the
//! answer that nterm's side panel gives: see `scripts/nterm-answer.sh`.
//!
//! nterm also installs a status line command: it is what gives nterm the model
//! name, cost and context use. Where the user already has one, nterm's chains
//! to it: it saves its snapshot, then runs the user's command and prints that
//! output, so their status line looks the same. Uninstalling restores the
//! original setting.
//!
//! The hook command finds the script through `$CLAUDE_CONFIG_DIR` or
//! `$HOME/.claude`, so the same settings work whether they were written from
//! inside WSL or from Windows through `\\wsl.localhost`, and for Claude Code
//! on Windows itself (where hooks run in Git Bash).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

/// The hook events nterm listens to.
///
/// `SessionEnd` may never reach nterm: Claude Code discards that hook's JSON
/// output, and the interface is closing anyway.
pub const HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "PostToolUseFailure",
    "Notification",
    "SubagentStart",
    "SubagentStop",
    "Stop",
    "StopFailure",
    "Interrupt",
    "PreCompact",
    "PostCompact",
    "PostModelSwitch",
];

/// The version of what the hooks and status line send, which goes out with every
/// event (`hook_version`). Raise it, here and in `scripts/nterm-hook.sh`, when
/// that or [`HOOK_EVENTS`] changes: nterm offers to update older hooks.
pub const HOOK_VERSION: u32 = 3;

/// The hook script (POSIX sh).
pub const HOOK_SCRIPT: &str = include_str!("../scripts/nterm-hook.sh");

/// The script that waits for an answer from nterm (POSIX sh).
pub const ANSWER_SCRIPT: &str = include_str!("../scripts/nterm-answer.sh");

/// The status line script (POSIX sh).
pub const STATUSLINE_SCRIPT: &str = include_str!("../scripts/nterm-statusline.sh");

/// The command each hook runs.
pub const HOOK_COMMAND: &str = r#"sh "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/nterm/nterm-hook.sh""#;

/// The command of the hook that waits for an answer. `exec` makes Claude Code its
/// parent, so that it notices when that is gone. Naming the same script as
/// [`HOOK_COMMAND`] lets an older nterm find it, and remove it.
pub const ANSWER_COMMAND: &str = r#"exec sh "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/nterm/nterm-hook.sh" --answer"#;

/// The status line command nterm installs when none is set.
pub const STATUSLINE_COMMAND: &str =
    r#"sh "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/nterm/nterm-statusline.sh""#;

/// The status line command when it chains to the user's own.
pub const STATUSLINE_CHAIN_COMMAND: &str =
    r#"sh "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/nterm/nterm-statusline.sh" --chain"#;

/// Seconds Claude Code waits for the hook (it normally takes ~15 ms).
pub const HOOK_TIMEOUT_SECS: u64 = 5;

/// The same for the hook that waits for an answer: longer than it ever does.
pub const ANSWER_TIMEOUT_SECS: u64 = 3600;

/// The event and tool whose dialog can be answered from nterm.
const ANSWER_EVENT: &str = "PermissionRequest";
const ANSWER_MATCHER: &str = "AskUserQuestion";
/// The argument that tells its command from the hook that listens.
const ANSWER_ARG: &str = "--answer";

const HOOK_MARKER: &str = "nterm/nterm-hook.sh";

/// Whether a status line command is one of nterm's.
fn is_our_statusline(command: &str) -> bool {
    command.contains(STATUSLINE_MARKER) || (command.contains(NATIVE_MARKER) && command.contains("--statusline"))
}
const STATUSLINE_MARKER: &str = "nterm/nterm-statusline.sh";
const SCRIPT_DIR: &str = "nterm";
const HOOK_FILE: &str = "nterm-hook.sh";
const ANSWER_FILE: &str = "nterm-answer.sh";
const STATUSLINE_FILE: &str = "nterm-statusline.sh";
/// The user's status line command, run by the script in chain mode.
const CHAIN_CMD_FILE: &str = "statusline-chain.cmd";
/// The user's whole `statusLine` setting, restored on uninstall.
const CHAIN_JSON_FILE: &str = "statusline-chain.json";
const BACKUP_SUFFIX: &str = ".nterm-backup";
const LAST_BACKUP_SUFFIX: &str = ".nterm-backup-last";
/// How often, and how long apart, to try again to replace a file that's in use.
const DENIED_RETRIES: u32 = 10;
const DENIED_WAIT: std::time::Duration = std::time::Duration::from_millis(20);

/// Options for [`install_hooks_with`].
#[derive(Debug, Clone)]
pub struct InstallOptions {
    /// Install nterm's status line command if the settings have none.
    pub statusline: bool,
    /// For Claude Code on Windows: copy this nterm executable to
    /// `<claude_dir>/nterm/nterm-hook.exe` and use it as the hook, run without a
    /// shell, instead of the `sh` script (Windows may have no `sh`).
    pub native_hook: Option<PathBuf>,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self { statusline: true, native_hook: None }
    }
}

/// The native hook's file name; nterm runs as the hook when started under it.
pub const NATIVE_HOOK_FILE: &str = "nterm-hook.exe";
/// The one before it, left behind if it was running during an update.
const OLD_NATIVE_HOOK_FILE: &str = "nterm-hook.old.exe";
const NATIVE_MARKER: &str = "nterm/nterm-hook.exe";

/// What happened to the `statusLine` setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusLineOutcome {
    /// None was set, so nterm's was installed.
    Installed,
    /// nterm's was already there (and is now current).
    Ours,
    /// The user has their own; nterm's now runs first and then theirs, whose
    /// output is what shows. Holds their command.
    Chained(String),
    /// The user has their own and chaining was off (or it has no command); it
    /// was left alone. nterm then gets no cost or context percentage.
    UserOwned(Option<String>),
    /// None is set and none was installed.
    NotSet,
}

/// The result of [`install_hooks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    pub settings_path: PathBuf,
    /// The settings from before this run, if it changed them.
    pub backup_path: Option<PathBuf>,
    pub hook_script: PathBuf,
    /// The status line script, when nterm's status line is in use.
    pub statusline_script: Option<PathBuf>,
    /// Events that got nterm's hook.
    pub added: Vec<String>,
    /// Events whose nterm hook was out of date and was replaced.
    pub updated: Vec<String>,
    /// Events that already had the current hook.
    pub unchanged: Vec<String>,
    pub statusline: StatusLineOutcome,
    /// Whether settings.json was rewritten.
    pub settings_changed: bool,
}

/// The result of [`uninstall_hooks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallReport {
    pub settings_path: PathBuf,
    /// Events nterm's hook was removed from.
    pub removed: Vec<String>,
    /// Whether nterm's status line was removed.
    pub statusline_removed: bool,
    /// Whether settings.json was rewritten.
    pub settings_changed: bool,
    /// Script files that were deleted.
    pub scripts_removed: Vec<PathBuf>,
}

/// Installs nterm's hooks (and status line, if none is set) into
/// `<claude_dir>/settings.json`. See the module docs.
pub fn install_hooks(claude_dir: &Path) -> Result<InstallReport> {
    install_hooks_with(claude_dir, &InstallOptions::default())
}

/// [`install_hooks`] with options.
pub fn install_hooks_with(claude_dir: &Path, options: &InstallOptions) -> Result<InstallReport> {
    let settings_path = claude_dir.join("settings.json");
    let original = read_settings(&settings_path)?;
    let mut settings = original
        .clone()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let root = settings
        .as_object_mut()
        .with_context(|| format!("{} is not a JSON object", settings_path.display()))?;

    let native = options.native_hook.as_ref().map(|exe| (exe.clone(), claude_dir.join(SCRIPT_DIR).join(NATIVE_HOOK_FILE)));
    if let Some((exe, dest)) = &native {
        install_native_hook(exe, dest)?;
    }
    let native_path = native.as_ref().map(|(_, dest)| slashed(dest));

    let mut added = Vec::new();
    let mut updated = Vec::new();
    let mut unchanged = Vec::new();
    {
        let hooks = root
            .entry("hooks")
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .context("\"hooks\" in settings.json is not an object")?;
        for &event in HOOK_EVENTS {
            let groups = hooks
                .entry(event)
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .with_context(|| format!("hooks.{event} in settings.json is not an array"))?;
            let handler = match &native_path {
                Some(path) => native_handler(event, path),
                None => hook_handler(event),
            };
            let mut merged = merge_hook(groups, &handler);
            // Claude Code on Windows itself: not until that has been tested there.
            let wanted = (event == ANSWER_EVENT && native_path.is_none()).then(answer_handler);
            if merge_answer(groups, wanted) && matches!(merged, Merge::Unchanged) {
                merged = Merge::Updated;
            }
            let list = match merged {
                Merge::Added => &mut added,
                Merge::Updated => &mut updated,
                Merge::Unchanged => &mut unchanged,
            };
            list.push(event.to_owned());
        }
    }

    let script_dir = claude_dir.join(SCRIPT_DIR);
    // The native status line goes through a shell (statusLine has no exec form), so
    // only use it when its path needs no quoting.
    let native_statusline = native_path.as_ref().filter(|p| !p.contains(' ')).map(|p| format!("{p} --statusline"));
    let statusline = match root.get_mut("statusLine") {
        None | Some(Value::Null) if options.statusline && native_path.is_some() => match &native_statusline {
            Some(cmd) => {
                root.insert("statusLine".into(), json!({ "type": "command", "command": cmd }));
                StatusLineOutcome::Installed
            }
            None => StatusLineOutcome::NotSet,
        },
        Some(current) if native_path.is_some() => {
            let command = current.get("command").and_then(Value::as_str).map(str::to_owned);
            match (command, &native_statusline) {
                (Some(c), Some(cmd)) if is_our_statusline(&c) => {
                    if let Some(obj) = current.as_object_mut() {
                        obj.insert("command".into(), json!(cmd));
                    }
                    StatusLineOutcome::Ours
                }
                (other, _) => StatusLineOutcome::UserOwned(other),
            }
        }
        None | Some(Value::Null) if options.statusline => {
            root.insert("statusLine".into(), statusline_setting());
            StatusLineOutcome::Installed
        }
        None | Some(Value::Null) => StatusLineOutcome::NotSet,
        Some(current) => {
            let command = current.get("command").and_then(Value::as_str).map(str::to_owned);
            match command {
                Some(c) if c.contains(STATUSLINE_MARKER) => {
                    let chained = c.contains("--chain") && script_dir.join(CHAIN_CMD_FILE).is_file();
                    if let Some(obj) = current.as_object_mut() {
                        obj.insert("type".into(), json!("command"));
                        let cmd = if chained { STATUSLINE_CHAIN_COMMAND } else { STATUSLINE_COMMAND };
                        obj.insert("command".into(), json!(cmd));
                    }
                    StatusLineOutcome::Ours
                }
                Some(c) if options.statusline && current.get("type").and_then(Value::as_str).is_none_or(|t| t == "command") => {
                    fs::create_dir_all(&script_dir).with_context(|| format!("creating {}", script_dir.display()))?;
                    write_atomic(&script_dir.join(CHAIN_CMD_FILE), format!("{c}\n").as_bytes())?;
                    write_atomic(&script_dir.join(CHAIN_JSON_FILE), serde_json::to_string_pretty(current)?.as_bytes())?;
                    if let Some(obj) = current.as_object_mut() {
                        obj.insert("command".into(), json!(STATUSLINE_CHAIN_COMMAND));
                    }
                    StatusLineOutcome::Chained(c)
                }
                other => StatusLineOutcome::UserOwned(other),
            }
        }
    };

    let hook_script = match &native {
        Some((_, dest)) => {
            // Scripts from an earlier sh-based install aren't used any more.
            for file in [HOOK_FILE, ANSWER_FILE, STATUSLINE_FILE] {
                let _ = fs::remove_file(script_dir.join(file));
            }
            dest.clone()
        }
        None => {
            let path = script_dir.join(HOOK_FILE);
            write_script(&script_dir.join(ANSWER_FILE), ANSWER_SCRIPT)?;
            write_script(&path, HOOK_SCRIPT)?;
            path
        }
    };
    let statusline_script = match statusline {
        _ if native.is_some() => None,
        StatusLineOutcome::Installed | StatusLineOutcome::Ours | StatusLineOutcome::Chained(_) => {
            let path = script_dir.join(STATUSLINE_FILE);
            write_script(&path, STATUSLINE_SCRIPT)?;
            Some(path)
        }
        _ => None,
    };

    let settings_changed = original.as_ref() != Some(&settings);
    let backup_path = if settings_changed {
        let backup = backup_settings(&settings_path, original.is_some())?;
        write_settings(&settings_path, &settings)?;
        backup
    } else {
        None
    };

    Ok(InstallReport {
        settings_path,
        backup_path,
        hook_script,
        statusline_script,
        added,
        updated,
        unchanged,
        statusline,
        settings_changed,
    })
}

/// Removes everything [`install_hooks`] added: nterm's hook handlers (from
/// any event), nterm's status line, and the scripts. Hooks and settings of
/// the user's own are kept, as is the backup.
pub fn uninstall_hooks(claude_dir: &Path) -> Result<UninstallReport> {
    let settings_path = claude_dir.join("settings.json");
    let original = read_settings(&settings_path)?;
    let mut removed = Vec::new();
    let mut statusline_removed = false;
    let mut settings_changed = false;

    if let Some(original) = &original {
        let mut settings = original.clone();
        if let Some(root) = settings.as_object_mut() {
            if let Some(Value::Object(hooks)) = root.get_mut("hooks") {
                for (event, groups) in hooks.iter_mut() {
                    if let Value::Array(groups) = groups
                        && remove_ours(groups)
                    {
                        removed.push(event.clone());
                    }
                }
                hooks.retain(|event, groups| {
                    !(removed.contains(event) && groups.as_array().is_some_and(Vec::is_empty))
                });
                if hooks.is_empty() && !removed.is_empty() {
                    root.remove("hooks");
                }
            }
            let ours = root
                .get("statusLine")
                .and_then(|s| s.get("command"))
                .and_then(Value::as_str)
                .is_some_and(is_our_statusline);
            if ours {
                // Put the user's own status line back if nterm's was chained to it.
                let saved = fs::read_to_string(claude_dir.join(SCRIPT_DIR).join(CHAIN_JSON_FILE))
                    .ok()
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .filter(Value::is_object);
                match saved {
                    Some(original) => {
                        root.insert("statusLine".into(), original);
                    }
                    None => {
                        root.remove("statusLine");
                    }
                }
                statusline_removed = true;
            }
        }
        if &settings != original {
            backup_settings(&settings_path, true)?;
            write_settings(&settings_path, &settings)?;
            settings_changed = true;
        }
    }

    let script_dir = claude_dir.join(SCRIPT_DIR);
    let mut scripts_removed = Vec::new();
    for file in [HOOK_FILE, ANSWER_FILE, STATUSLINE_FILE, CHAIN_CMD_FILE, CHAIN_JSON_FILE, NATIVE_HOOK_FILE, OLD_NATIVE_HOOK_FILE] {
        let path = script_dir.join(file);
        match fs::remove_file(&path) {
            Ok(()) => scripts_removed.push(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            // The hook executable may be running right now; it's harmless left behind.
            Err(_) if file == NATIVE_HOOK_FILE || file == OLD_NATIVE_HOOK_FILE => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
        }
    }
    let _ = fs::remove_dir_all(script_dir.join("status"));
    let _ = fs::remove_dir_all(script_dir.join(crate::answer::FOLDER));
    let _ = fs::remove_dir(&script_dir); // only if empty

    Ok(UninstallReport {
        settings_path,
        removed,
        statusline_removed,
        settings_changed,
        scripts_removed,
    })
}

/// The native handler: the copied executable, run directly (exec form). Claude Code
/// versions without exec form run `command` in a shell, which works as long as the
/// path has no spaces; the executable knows it's the hook by its name either way.
fn native_handler(event: &str, path: &str) -> Value {
    let mut handler = json!({ "type": "command", "command": path, "args": ["--claude-hook"] });
    if event != "SessionEnd" {
        handler["timeout"] = json!(HOOK_TIMEOUT_SECS);
    }
    handler
}

/// The handler nterm installs for `event`.
fn hook_handler(event: &str) -> Value {
    let mut handler = json!({ "type": "command", "command": HOOK_COMMAND });
    // SessionEnd hooks share a 1.5 s budget that a longer per-hook timeout
    // raises; leave it alone there.
    if event != "SessionEnd" {
        handler["timeout"] = json!(HOOK_TIMEOUT_SECS);
    }
    handler
}

/// The handler that waits for an answer from nterm.
fn answer_handler() -> Value {
    json!({ "type": "command", "command": ANSWER_COMMAND, "timeout": ANSWER_TIMEOUT_SECS })
}

fn statusline_setting() -> Value {
    json!({ "type": "command", "command": STATUSLINE_COMMAND })
}

fn is_ours(handler: &Value) -> bool {
    handler
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| c.contains(HOOK_MARKER) || c.contains(NATIVE_MARKER))
}

/// Whether one of [`is_ours`] is the one that waits for an answer.
fn is_answer(handler: &Value) -> bool {
    let arg = |a: &Value| a.as_str() == Some(ANSWER_ARG);
    handler.get("command").and_then(Value::as_str).is_some_and(|c| c.split_whitespace().any(|w| w == ANSWER_ARG))
        || handler.get("args").and_then(Value::as_array).is_some_and(|a| a.iter().any(arg))
}

/// `path` with forward slashes, which both Git Bash and PowerShell accept.
fn slashed(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Whether nterm's hooks were installed into this Claude Code settings
/// directory before.
pub fn hooks_installed(claude_dir: &Path) -> bool {
    [HOOK_FILE, NATIVE_HOOK_FILE].iter().any(|f| claude_dir.join(SCRIPT_DIR).join(f).is_file())
}

/// Copies the nterm executable to be the native hook. Windows won't replace a
/// copy that's running (a hook at work right now) but lets it be renamed.
fn install_native_hook(exe: &Path, dest: &Path) -> Result<()> {
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let same = fs::metadata(exe).ok().zip(fs::metadata(dest).ok()).is_some_and(|(a, b)| a.len() == b.len())
        && fs::read(exe).ok() == fs::read(dest).ok();
    if same {
        return Ok(());
    }
    let tmp = dest.with_extension("exe.new");
    fs::copy(exe, &tmp).with_context(|| format!("copying {} to {}", exe.display(), tmp.display()))?;
    let aside = dest.with_file_name(OLD_NATIVE_HOOK_FILE);
    let _ = fs::remove_file(&aside);
    if fs::rename(&tmp, dest).is_ok() {
        return Ok(());
    }
    let moved = fs::rename(dest, &aside).and_then(|()| fs::rename(&tmp, dest));
    if let Err(e) = moved {
        let _ = fs::remove_file(&tmp);
        if !dest.exists() {
            let _ = fs::rename(&aside, dest);
        }
        return Err(e).with_context(|| format!("installing {}", dest.display()));
    }
    let _ = fs::remove_file(&aside); // still running: the next install removes it
    Ok(())
}

enum Merge {
    Added,
    Updated,
    Unchanged,
}

/// Puts `wanted` into an event's matcher groups: replaces the first nterm
/// handler found, drops any further copies, or adds a new group. The one that
/// waits for an answer isn't touched: that's for [`merge_answer`].
fn merge_hook(groups: &mut Vec<Value>, wanted: &Value) -> Merge {
    let mut result = None;
    for group in groups.iter_mut() {
        let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut i = 0;
        while i < handlers.len() {
            if !is_ours(&handlers[i]) || is_answer(&handlers[i]) {
                i += 1;
            } else if result.is_some() {
                handlers.remove(i);
                result = Some(Merge::Updated);
            } else {
                result = Some(if &handlers[i] == wanted {
                    Merge::Unchanged
                } else {
                    handlers[i] = wanted.clone();
                    Merge::Updated
                });
                i += 1;
            }
        }
    }
    // Groups emptied by dropping duplicates.
    groups.retain(|g| {
        g.get("hooks")
            .and_then(Value::as_array)
            .is_none_or(|h| !h.is_empty())
    });
    result.unwrap_or_else(|| {
        groups.push(json!({ "hooks": [wanted.clone()] }));
        Merge::Added
    })
}

/// Leaves exactly `wanted` of the handlers that wait for an answer, in a group for
/// its tool alone, or none. It comes after the one that listens: an older nterm keeps
/// the first of its handlers that it finds, and removes the others. Returns whether
/// anything changed.
fn merge_answer(groups: &mut Vec<Value>, wanted: Option<Value>) -> bool {
    let ours = |h: &Value| is_ours(h) && is_answer(h);
    let listens = |g: &Value| g.get("hooks").and_then(Value::as_array).is_some_and(|h| h.iter().any(|h| is_ours(h) && !is_answer(h)));
    let after = groups.iter().position(listens);
    let mut found = Vec::new();
    for (i, group) in groups.iter().enumerate() {
        for h in group.get("hooks").and_then(Value::as_array).into_iter().flatten().filter(|h| ours(h)) {
            found.push((Some(i) > after && group["matcher"] == ANSWER_MATCHER).then_some(h));
        }
    }
    let current = match &wanted {
        Some(w) => found == [Some(w)],
        None => found.is_empty(),
    };
    if current {
        return false;
    }
    remove_handlers(groups, ours);
    groups.extend(wanted.map(|w| json!({ "matcher": ANSWER_MATCHER, "hooks": [w] })));
    true
}

/// Removes nterm's handlers from an event's groups; true if any were found.
fn remove_ours(groups: &mut Vec<Value>) -> bool {
    remove_handlers(groups, is_ours)
}

fn remove_handlers(groups: &mut Vec<Value>, which: impl Fn(&Value) -> bool) -> bool {
    let mut found = false;
    groups.retain_mut(|group| {
        let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = handlers.len();
        handlers.retain(|h| !which(h));
        if handlers.len() == before {
            return true;
        }
        found = true;
        !handlers.is_empty()
    });
    found
}

fn read_settings(path: &Path) -> Result<Option<Value>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .with_context(|| format!("{} is not valid JSON; not touching it", path.display()))?;
    if !value.is_object() {
        bail!("{} is not a JSON object; not touching it", path.display());
    }
    Ok(Some(value))
}

/// Copies settings.json to settings.json.nterm-backup unless that exists (it holds the
/// settings from before nterm), and to settings.json.nterm-backup-last every time.
/// Returns the first of the two that was made, or `None` with nothing to back up.
fn backup_settings(path: &Path, exists: bool) -> Result<Option<PathBuf>> {
    if !exists {
        return Ok(None);
    }
    let with = |suffix| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let (first, last) = (with(BACKUP_SUFFIX), with(LAST_BACKUP_SUFFIX));
    let copy = |to: &Path| fs::copy(path, to).with_context(|| format!("backing up to {}", to.display()));
    // A copy of a read-only file can't be written to.
    let _ = fs::remove_file(&last);
    copy(&last)?;
    if first.exists() {
        return Ok(Some(last));
    }
    copy(&first)?;
    Ok(Some(first))
}

fn write_settings(path: &Path, settings: &Value) -> Result<()> {
    let mut text = serde_json::to_string_pretty(settings)?;
    text.push('\n');
    write_atomic(path, text.as_bytes())
}

fn write_script(path: &Path, content: &str) -> Result<()> {
    let up_to_date = fs::read(path).is_ok_and(|old| old == content.as_bytes());
    if !up_to_date {
        write_atomic(path, content.as_bytes())?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("making {} executable", path.display()))?;
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".nterm-tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    while_denied(|| fs::rename(&tmp, path)).with_context(|| format!("replacing {}", path.display()))
}

/// Does `replace`, again for a moment while access is denied: Windows won't replace a
/// file that something has open, as Claude Code does with a hook it runs.
fn while_denied(mut replace: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    for _ in 0..DENIED_RETRIES {
        match replace() {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => std::thread::sleep(DENIED_WAIT),
            done => return done,
        }
    }
    replace()
}

/// Where a candidate Claude Code settings directory lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeDirLocation {
    /// This machine's own: `~/.claude` (`%USERPROFILE%\.claude` on Windows), or
    /// `$CLAUDE_CONFIG_DIR`.
    Local,
    /// A user's `~/.claude` inside a WSL distro.
    Wsl { distro: String, user: String },
}

/// A candidate Claude Code settings directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeDir {
    pub path: PathBuf,
    pub location: ClaudeDirLocation,
    /// Whether the directory exists (WSL candidates always do).
    pub exists: bool,
}

/// The Claude Code settings directories: this machine's own (always listed,
/// with `exists` telling whether it's there): `$CLAUDE_CONFIG_DIR`, else
/// `~/.claude` (`%USERPROFILE%\.claude` on Windows, `$HOME/.claude` on macOS
/// and Linux); and on a Windows host, for each WSL distro named, every
/// `\\wsl.localhost\<distro>\home\<user>\.claude` (and `\root\.claude`) that
/// exists. Listing a distro's files starts it if it isn't running.
pub fn candidate_claude_dirs(distros: &[&str]) -> Vec<ClaudeDir> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from);
    let mut dirs = candidate_claude_dirs_in(home.as_deref(), distros, wsl_distro_root);
    // Claude Code's own setting for where its config lives.
    if let Some(own) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()).map(PathBuf::from)
        && let Some(local) = dirs.iter_mut().find(|d| d.location == ClaudeDirLocation::Local)
    {
        local.exists = own.is_dir();
        local.path = own;
    }
    dirs
}

/// [`candidate_claude_dirs`] with the profile directory and the way to reach
/// a distro's root filesystem passed in.
pub fn candidate_claude_dirs_in(
    user_profile: Option<&Path>,
    distros: &[&str],
    distro_root: impl Fn(&str) -> PathBuf,
) -> Vec<ClaudeDir> {
    let mut dirs = Vec::new();
    if let Some(profile) = user_profile {
        let path = profile.join(".claude");
        dirs.push(ClaudeDir {
            exists: path.is_dir(),
            path,
            location: ClaudeDirLocation::Local,
        });
    }
    for &distro in distros {
        let root = distro_root(distro);
        let mut homes: Vec<(String, PathBuf)> = fs::read_dir(root.join("home"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.path(),
                )
            })
            .collect();
        homes.sort();
        homes.push(("root".into(), root.join("root")));
        for (user, home) in homes {
            let path = home.join(".claude");
            if path.is_dir() {
                dirs.push(ClaudeDir {
                    path,
                    location: ClaudeDirLocation::Wsl {
                        distro: distro.to_owned(),
                        user,
                    },
                    exists: true,
                });
            }
        }
    }
    dirs
}

/// A WSL distro's root as a Windows path: `\\wsl.localhost\<distro>`.
pub fn wsl_distro_root(distro: &str) -> PathBuf {
    PathBuf::from(format!(r"\\wsl.localhost\{distro}\"))
}

/// A Linux path inside a WSL distro as a Windows path, for reading a
/// transcript from nterm: `/home/u/x.jsonl` in `Ubuntu` gives
/// `\\wsl.localhost\Ubuntu\home\u\x.jsonl`.
pub fn wsl_unc_path(distro: &str, linux_path: &str) -> PathBuf {
    let rest = linux_path.trim_start_matches('/').replace('/', "\\");
    PathBuf::from(format!(r"\\wsl.localhost\{distro}\{rest}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "nterm-claude-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn read(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    const USER_SETTINGS: &str = r#"{
  "model": "opus",
  "permissions": { "allow": ["Bash(git status)"] },
  "hooks": {
    "PreToolUse": [
      { "matcher": "Bash", "hooks": [ { "type": "command", "command": "~/bin/check-bash.sh" } ] }
    ],
    "Notification": [
      { "matcher": "permission_prompt", "hooks": [ { "type": "command", "command": "notify-send hi" } ] }
    ]
  },
  "statusLine": { "type": "command", "command": "~/.claude/statusline.sh", "padding": 2 },
  "zzz": [1, 2, 3]
}
"#;

    /// Windows builds install these in WSL, where sh takes a CR as part of the
    /// line. A checkout without .gitattributes can add them.
    #[test]
    fn scripts_have_no_carriage_returns() {
        for (name, script) in [
            ("nterm-hook.sh", HOOK_SCRIPT),
            ("nterm-answer.sh", ANSWER_SCRIPT),
            ("nterm-statusline.sh", STATUSLINE_SCRIPT),
        ] {
            assert!(!script.contains('\r'), "{name} has CRLF line endings");
        }
    }

    #[test]
    fn install_preserves_and_is_idempotent() {
        let tmp = TempDir::new();
        let settings_path = tmp.0.join("settings.json");
        fs::write(&settings_path, USER_SETTINGS).unwrap();

        let report = install_hooks(&tmp.0).unwrap();
        assert!(report.settings_changed);
        assert_eq!(report.added.len(), HOOK_EVENTS.len());
        // The user's status line is chained, not replaced.
        assert_eq!(report.statusline, StatusLineOutcome::Chained("~/.claude/statusline.sh".into()));
        assert!(report.statusline_script.as_ref().unwrap().exists());
        assert_eq!(fs::read_to_string(tmp.0.join("nterm").join(CHAIN_CMD_FILE)).unwrap(), "~/.claude/statusline.sh\n");
        let backup = report.backup_path.clone().unwrap();
        assert_eq!(fs::read_to_string(&backup).unwrap(), USER_SETTINGS);

        let settings = read(&settings_path);
        // Other keys survive, in their original order.
        let keys: Vec<&str> = settings
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["model", "permissions", "hooks", "statusLine", "zzz"]);
        assert_eq!(settings["statusLine"]["padding"], 2);
        assert_eq!(settings["statusLine"]["command"], STATUSLINE_CHAIN_COMMAND);
        assert_eq!(settings["permissions"]["allow"][0], "Bash(git status)");
        // The user's hooks come first and are untouched.
        let pre = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0]["hooks"][0]["command"], "~/bin/check-bash.sh");
        assert_eq!(pre[1]["hooks"][0]["command"], HOOK_COMMAND);
        assert_eq!(pre[1]["hooks"][0]["timeout"], HOOK_TIMEOUT_SECS);
        assert!(pre[1].get("matcher").is_none());
        assert!(
            settings["hooks"]["SessionEnd"][0]["hooks"][0]
                .get("timeout")
                .is_none()
        );
        assert_eq!(
            settings["hooks"]["Notification"].as_array().unwrap().len(),
            2
        );

        let script = fs::read_to_string(&report.hook_script).unwrap();
        assert!(script.starts_with("#!/bin/sh"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&report.hook_script)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
        }

        // Again: nothing changes, nothing is duplicated, the backup stays.
        let before = fs::read_to_string(&settings_path).unwrap();
        let again = install_hooks(&tmp.0).unwrap();
        assert!(!again.settings_changed);
        assert_eq!(again.statusline, StatusLineOutcome::Ours);
        assert_eq!(again.unchanged.len(), HOOK_EVENTS.len());
        assert_eq!(again.backup_path, None);
        assert_eq!(fs::read_to_string(&settings_path).unwrap(), before);
        assert_eq!(fs::read_to_string(&backup).unwrap(), USER_SETTINGS);

        // Uninstall leaves exactly the user's settings.
        let un = uninstall_hooks(&tmp.0).unwrap();
        assert!(un.settings_changed);
        assert_eq!(fs::read_to_string(tmp.0.join("settings.json.nterm-backup-last")).unwrap(), before);
        assert_eq!(un.removed.len(), HOOK_EVENTS.len());
        assert!(un.statusline_removed);
        assert_eq!(
            read(&settings_path),
            serde_json::from_str::<Value>(USER_SETTINGS).unwrap()
        );
        assert!(!tmp.0.join("nterm").exists());
        assert!(backup.exists());
    }

    /// Every handler of nterm's for permission requests: its matcher and command.
    fn permission_hooks(settings: &Value) -> Vec<(Option<&str>, &str)> {
        let groups = settings["hooks"][ANSWER_EVENT].as_array().unwrap();
        let handlers = |g: &'_ Value| g["hooks"].as_array().unwrap().iter().filter(|h| is_ours(h)).count();
        groups.iter().filter(|g| handlers(g) > 0).map(|g| (g["matcher"].as_str(), g["hooks"][0]["command"].as_str().unwrap())).collect()
    }

    #[test]
    fn the_hook_that_waits_for_an_answer_has_its_own_group() {
        const BOTH: [(Option<&str>, &str); 2] = [(None, HOOK_COMMAND), (Some(ANSWER_MATCHER), ANSWER_COMMAND)];
        let tmp = TempDir::new();
        let settings_path = tmp.0.join("settings.json");
        let own = json!({ "matcher": "AskUserQuestion", "hooks": [{ "type": "command", "command": "my-own --answer" }] });
        // As an nterm up to 0.19 left it, with a hook of the user's own.
        let old = json!({ "hooks": { "PermissionRequest": [{ "hooks": [hook_handler("Stop")] }, own] } });
        fs::write(&settings_path, old.to_string()).unwrap();
        let report = install_hooks(&tmp.0).unwrap();
        assert_eq!(report.updated, [ANSWER_EVENT]);
        assert_eq!(fs::read_to_string(tmp.0.join("nterm").join(ANSWER_FILE)).unwrap(), ANSWER_SCRIPT);
        let settings = read(&settings_path);
        assert_eq!(permission_hooks(&settings), BOTH);
        assert_eq!(settings["hooks"][ANSWER_EVENT][1], own);
        assert_eq!(settings["hooks"][ANSWER_EVENT][2]["hooks"][0]["timeout"], ANSWER_TIMEOUT_SECS);
        // No other event has it, and doing it again changes nothing.
        assert_eq!(settings.to_string().matches("nterm-hook.sh\\\" --answer").count(), 1);
        assert!(!install_hooks(&tmp.0).unwrap().settings_changed);

        // Out of order, doubled, for every tool or with an old timeout: it's put right.
        let ours = |matcher: Option<&str>, timeout: u64| {
            let mut g = json!({ "hooks": [answer_handler()] });
            g["hooks"][0]["timeout"] = json!(timeout);
            if let Some(m) = matcher {
                g["matcher"] = json!(m);
            }
            g
        };
        let (good, listens) = (ours(Some(ANSWER_MATCHER), ANSWER_TIMEOUT_SECS), json!({ "hooks": [hook_handler(ANSWER_EVENT)] }));
        for groups in [
            json!([good]),
            json!([good, listens]),
            json!([listens, good, good]),
            json!([listens, ours(None, ANSWER_TIMEOUT_SECS)]),
            json!([listens, ours(Some(ANSWER_MATCHER), 60)]),
        ] {
            let mut settings = settings.clone();
            settings["hooks"][ANSWER_EVENT] = groups.clone();
            fs::write(&settings_path, settings.to_string()).unwrap();
            assert!(install_hooks(&tmp.0).unwrap().settings_changed, "{groups}");
            assert_eq!(read(&settings_path)["hooks"][ANSWER_EVENT], json!([listens, good]), "{groups}");
        }

        fs::create_dir_all(tmp.0.join("nterm").join(crate::answer::FOLDER)).unwrap();
        fs::write(&settings_path, settings.to_string()).unwrap();
        uninstall_hooks(&tmp.0).unwrap();
        assert_eq!(read(&settings_path)["hooks"], json!({ "PermissionRequest": [own] }));
        assert!(!tmp.0.join("nterm").exists());
    }

    /// Not until it's tested with Claude Code on Windows itself.
    #[test]
    fn the_native_hook_does_not_wait_for_answers() {
        let tmp = TempDir::new();
        let exe = tmp.0.join("fake-nterm.exe");
        fs::write(&exe, b"MZ fake").unwrap();
        install_hooks(&tmp.0).unwrap();
        install_hooks_with(&tmp.0, &InstallOptions { native_hook: Some(exe), ..Default::default() }).unwrap();
        let settings = read(&tmp.0.join("settings.json"));
        assert_eq!(settings["hooks"][ANSWER_EVENT].as_array().unwrap().len(), 1);
        assert!(!settings.to_string().contains(ANSWER_ARG) && !tmp.0.join("nterm").join(ANSWER_FILE).exists());
    }

    #[test]
    fn native_hook_for_windows() {
        let tmp = TempDir::new();
        let exe = tmp.0.join("fake-nterm.exe");
        fs::write(&exe, b"MZ fake").unwrap();
        // An earlier sh-based install gets replaced.
        install_hooks(&tmp.0).unwrap();
        let options = InstallOptions { native_hook: Some(exe.clone()), ..Default::default() };
        let report = install_hooks_with(&tmp.0, &options).unwrap();
        assert_eq!(report.updated.len(), HOOK_EVENTS.len());
        let dest = tmp.0.join("nterm").join(NATIVE_HOOK_FILE);
        assert_eq!(fs::read(&dest).unwrap(), b"MZ fake");
        let settings = read(&tmp.0.join("settings.json"));
        let stop = &settings["hooks"]["Stop"][0]["hooks"][0];
        assert_eq!(stop["command"], slashed(&dest));
        assert_eq!(stop["args"], json!(["--claude-hook"]));
        assert_eq!(settings["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert!(!stop["command"].as_str().unwrap().contains('\\'));
        // The sh status line from before becomes the native one (no spaces in temp paths here).
        if !slashed(&dest).contains(' ') {
            assert_eq!(report.statusline, StatusLineOutcome::Ours);
            assert_eq!(settings["statusLine"]["command"], format!("{} --statusline", slashed(&dest)));
        }
        // Again: unchanged.
        assert!(!install_hooks_with(&tmp.0, &options).unwrap().settings_changed);
        assert!(hooks_installed(&tmp.0) && !hooks_installed(&tmp.0.join("elsewhere")));
        // An update while the hook ran left the old one behind.
        fs::write(dest.with_file_name("nterm-hook.old.exe"), b"MZ old").unwrap();
        let un = uninstall_hooks(&tmp.0).unwrap();
        assert_eq!(un.removed.len(), HOOK_EVENTS.len());
        assert!(!dest.parent().unwrap().exists(), "nothing of nterm's stays");
        let settings = read(&tmp.0.join("settings.json"));
        assert!(settings.get("statusLine").is_none() && settings.get("hooks").is_none());
    }

    #[test]
    fn every_change_backs_up_what_was_there() {
        let tmp = TempDir::new();
        let settings_path = tmp.0.join("settings.json");
        let (first, last) = (tmp.0.join("settings.json.nterm-backup"), tmp.0.join("settings.json.nterm-backup-last"));
        fs::write(&settings_path, USER_SETTINGS).unwrap();
        assert_eq!(install_hooks(&tmp.0).unwrap().backup_path.as_ref(), Some(&first));
        // Months later, with other settings, an update changes the hooks.
        for model in ["sonnet", "haiku"] {
            let mut settings = read(&settings_path);
            settings["model"] = json!(model);
            settings["hooks"].as_object_mut().unwrap().remove("Interrupt");
            let now = serde_json::to_string(&settings).unwrap();
            fs::write(&settings_path, &now).unwrap();
            let report = install_hooks(&tmp.0).unwrap();
            assert_eq!((report.added.as_slice(), report.backup_path.as_ref()), (&["Interrupt".to_string()][..], Some(&last)));
            assert_eq!(fs::read_to_string(&last).unwrap(), now);
        }
        assert_eq!(fs::read_to_string(&first).unwrap(), USER_SETTINGS);
    }

    #[test]
    fn a_file_in_use_is_tried_again() {
        let fails = |n: u32, kind: io::ErrorKind| {
            let mut tries = 0;
            let result = while_denied(|| {
                tries += 1;
                if tries > n { Ok(()) } else { Err(kind.into()) }
            });
            (result.map_err(|e| e.kind()), tries)
        };
        use io::ErrorKind::{NotFound, PermissionDenied};
        assert_eq!(fails(0, PermissionDenied), (Ok(()), 1));
        assert_eq!(fails(3, PermissionDenied), (Ok(()), 4));
        assert_eq!(fails(99, PermissionDenied), (Err(PermissionDenied), 11), "not for ever");
        assert_eq!(fails(3, NotFound), (Err(NotFound), 1));
    }

    /// Not a test of its own: what the next one runs.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn busy_for_two_seconds() {
        std::thread::sleep(std::time::Duration::from_secs(2));
    }

    #[cfg(windows)]
    #[test]
    fn replaces_a_native_hook_that_is_running() {
        let tmp = TempDir::new();
        let (dest, newer) = (tmp.0.join(NATIVE_HOOK_FILE), tmp.0.join("nterm.exe"));
        fs::copy(std::env::current_exe().unwrap(), &dest).unwrap();
        fs::write(&newer, b"MZ newer").unwrap();
        let mut running = std::process::Command::new(&dest)
            .args(["--ignored", "--exact", "install::tests::busy_for_two_seconds"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(500));
        install_native_hook(&newer, &dest).unwrap();
        assert!(running.try_wait().unwrap().is_none(), "it was still running");
        assert_eq!(fs::read(&dest).unwrap(), b"MZ newer");
        running.wait().unwrap();
    }

    #[test]
    fn install_fresh_with_statusline_and_upgrade() {
        let tmp = TempDir::new();
        let report = install_hooks(&tmp.0).unwrap();
        assert_eq!(report.backup_path, None); // nothing to back up
        assert_eq!(report.statusline, StatusLineOutcome::Installed);
        assert!(report.statusline_script.as_ref().unwrap().exists());
        let settings_path = tmp.0.join("settings.json");
        let settings = read(&settings_path);
        assert_eq!(settings["statusLine"]["command"], STATUSLINE_COMMAND);
        // Spelled out, as the state model needs them: without the last, Esc leaves
        // a session at work.
        for event in ["UserPromptSubmit", "Stop", "SubagentStop", "Notification", "Interrupt"] {
            assert_eq!(settings["hooks"][event][0]["hooks"][0]["command"], HOOK_COMMAND, "{event}");
        }

        // An older nterm entry (different timeout) plus a stray duplicate.
        let mut settings = settings;
        settings["hooks"]["Stop"][0]["hooks"][0]["timeout"] = json!(30);
        settings["hooks"]["Stop"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "hooks": [ { "type": "command", "command": "sh ~/.claude/nterm/nterm-hook.sh" } ] }));
        fs::write(&settings_path, serde_json::to_string(&settings).unwrap()).unwrap();

        let report = install_hooks(&tmp.0).unwrap();
        assert_eq!(report.updated, ["Stop"]);
        assert_eq!(report.statusline, StatusLineOutcome::Ours);
        assert!(report.backup_path.is_some());
        let stop = read(&settings_path)["hooks"]["Stop"].clone();
        assert_eq!(stop, json!([{ "hooks": [hook_handler("Stop")] }]));

        let un = uninstall_hooks(&tmp.0).unwrap();
        assert!(un.statusline_removed);
        assert_eq!(read(&settings_path), json!({}));
        assert_eq!(un.scripts_removed.len(), 3);
    }

    #[test]
    fn without_statusline_and_bad_settings() {
        let tmp = TempDir::new();
        let report = install_hooks_with(&tmp.0, &InstallOptions { statusline: false, native_hook: None }).unwrap();
        assert_eq!(report.statusline, StatusLineOutcome::NotSet);
        assert!(
            read(&tmp.0.join("settings.json"))
                .get("statusLine")
                .is_none()
        );

        let bad = TempDir::new();
        fs::write(bad.0.join("settings.json"), "{ \"a\": 1, // comment\n}").unwrap();
        assert!(install_hooks(&bad.0).is_err());
        assert!(!bad.0.join("settings.json.nterm-backup").exists());
        fs::write(bad.0.join("settings.json"), r#"{"hooks": []}"#).unwrap();
        assert!(install_hooks(&bad.0).is_err());
        assert_eq!(
            fs::read_to_string(bad.0.join("settings.json")).unwrap(),
            r#"{"hooks": []}"#
        );
    }

    #[test]
    fn candidate_dirs() {
        let tmp = TempDir::new();
        let profile = tmp.0.join("profile");
        fs::create_dir_all(&profile).unwrap();
        let ubuntu = tmp.0.join("Ubuntu");
        fs::create_dir_all(ubuntu.join("home/someone/.claude")).unwrap();
        fs::create_dir_all(ubuntu.join("home/other")).unwrap();
        fs::create_dir_all(ubuntu.join("root/.claude")).unwrap();

        let dirs =
            candidate_claude_dirs_in(Some(&profile), &["Ubuntu", "Missing"], |d| tmp.0.join(d));
        assert_eq!(dirs.len(), 3);
        assert_eq!(dirs[0].location, ClaudeDirLocation::Local);
        assert!(!dirs[0].exists);
        assert_eq!(dirs[1].path, ubuntu.join("home/someone/.claude"));
        assert_eq!(
            dirs[1].location,
            ClaudeDirLocation::Wsl {
                distro: "Ubuntu".into(),
                user: "someone".into()
            }
        );
        assert_eq!(
            dirs[2].location,
            ClaudeDirLocation::Wsl {
                distro: "Ubuntu".into(),
                user: "root".into()
            }
        );

        assert_eq!(
            wsl_unc_path("Ubuntu", "/home/u/.claude/projects/x.jsonl"),
            PathBuf::from(r"\\wsl.localhost\Ubuntu\home\u\.claude\projects\x.jsonl")
        );
    }
}
