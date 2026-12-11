//! The window's tabs, splits and directories, saved so the next start can reopen them.
//!
//! The running nterm rewrites `session.json` (next to config.toml) every few seconds
//! and once more when the window closes. A second nterm started while the first is
//! still running sees a fresh file marked `running` and starts with a plain tab,
//! leaving the session to the first one.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::panes::Dir;

/// How often the running window saves, and how old a `running` file has to be to
/// count as left behind by a crash rather than owned by another window.
pub const SAVE_EVERY: Duration = Duration::from_secs(5);
const STALE_AFTER: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    /// The window is still open (false after a clean close).
    pub running: bool,
    pub active: usize,
    pub maximized: bool,
    /// Window size in logical pixels.
    pub width: f64,
    pub height: f64,
    pub tabs: Vec<SavedTab>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedTab {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub zoomed: bool,
    /// The focused pane, counting the tree's panes left to right.
    #[serde(default)]
    pub focus: usize,
    /// The tab's color, by name ("blue").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub tree: SavedNode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SavedNode {
    Pane {
        profile: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// The Claude Code session running there, to resume.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claude: Option<String>,
        /// The WSL distro Claude ran in, when the pane's own profile isn't WSL
        /// (`wsl` typed into PowerShell).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        distro: Option<String>,
        /// Claude's permission mode (`bypassPermissions` for `--dangerously-skip-permissions`),
        /// so it resumes the way it was started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },
    Split {
        dir: SavedDir,
        ratio: f32,
        a: Box<SavedNode>,
        b: Box<SavedNode>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SavedDir {
    Right,
    Down,
}

impl From<Dir> for SavedDir {
    fn from(d: Dir) -> Self {
        match d {
            Dir::Right => SavedDir::Right,
            Dir::Down => SavedDir::Down,
        }
    }
}

impl From<SavedDir> for Dir {
    fn from(d: SavedDir) -> Self {
        match d {
            SavedDir::Right => Dir::Right,
            SavedDir::Down => Dir::Down,
        }
    }
}

pub fn path() -> PathBuf {
    nterm_config::Config::path().with_file_name("session.json")
}

/// The saved session to restore, unless another nterm window is using it.
pub fn load() -> Option<Session> {
    let path = path();
    let text = std::fs::read_to_string(&path).ok()?;
    let session: Session = match serde_json::from_str(&text) {
        Ok(s) => s,
        Err(e) => {
            log::warn!("ignoring {}: {e}", path.display());
            return None;
        }
    };
    let age = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok());
    if session.running && age.is_some_and(|a| a < STALE_AFTER) {
        log::info!("another nterm window owns the session; starting fresh");
        return None;
    }
    Some(session).filter(|s| !s.tabs.is_empty())
}

/// Whether another nterm window is saving the session right now.
pub fn owned_elsewhere() -> bool {
    let path = path();
    let fresh = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|a| a < STALE_AFTER);
    fresh
        && std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Session>(&t).ok())
            .is_some_and(|s| s.running)
}

pub fn save(session: &Session) {
    let path = path();
    let Ok(json) = serde_json::to_string_pretty(session) else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Write then rename, so a crash mid-write can't leave half a file.
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, &path)) {
        log::warn!("could not save {}: {e}", path.display());
    }
}

/// Forget the session (every tab was closed, so the next start is a fresh one).
pub fn clear() {
    let _ = std::fs::remove_file(path());
}

/// A Claude Code session id is a UUID; anything else in the file is ignored rather
/// than typed into a shell.
pub fn valid_claude_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// What to type to resume Claude session `id`, in the permission mode it had.
/// Only known modes become flags: the file is typed into a shell.
pub fn resume_command(id: &str, mode: Option<&str>) -> Option<String> {
    if !valid_claude_id(id) {
        return None;
    }
    let flag = match mode {
        Some("bypassPermissions") => " --dangerously-skip-permissions",
        Some("acceptEdits") => " --permission-mode acceptEdits",
        Some("plan") => " --permission-mode plan",
        Some("auto") => " --permission-mode auto",
        Some("dontAsk") => " --permission-mode dontAsk",
        _ => "",
    };
    Some(format!("claude --resume {id}{flag}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_json() {
        let session = Session {
            running: true,
            active: 1,
            maximized: false,
            width: 1280.0,
            height: 800.0,
            tabs: vec![
                SavedTab { name: None, zoomed: false, focus: 0, color: None, tree: SavedNode::Pane { profile: "Ubuntu".into(), cwd: Some("/home/me".into()), claude: None, distro: None, mode: None } },
                SavedTab {
                    name: Some("work".into()),
                    zoomed: true,
                    focus: 1,
                    color: Some("blue".into()),
                    tree: SavedNode::Split {
                        dir: SavedDir::Right,
                        ratio: 0.6,
                        a: Box::new(SavedNode::Pane { profile: "PowerShell".into(), cwd: Some(r"C:\src".into()), claude: None, distro: None, mode: None }),
                        b: Box::new(SavedNode::Pane {
                            profile: "Ubuntu".into(),
                            cwd: None,
                            claude: Some("0b9a7c4e-1f2d-4e5a-9c3b-7d8e6f5a4b3c".into()),
                            distro: Some("Ubuntu".into()),
                            mode: Some("bypassPermissions".into()),
                        }),
                    },
                },
            ],
        };
        let json = serde_json::to_string(&session).unwrap();
        assert!(json.contains(r#""kind":"split""#) && json.contains(r#""dir":"right""#));
        assert_eq!(serde_json::from_str::<Session>(&json).unwrap(), session);
    }

    #[test]
    fn reads_sessions_saved_before_distro() {
        let json = r#"{"kind":"pane","profile":"Windows PowerShell","cwd":"/home/me/src","claude":"abc"}"#;
        let node: SavedNode = serde_json::from_str(json).unwrap();
        assert_eq!(node, SavedNode::Pane { profile: "Windows PowerShell".into(), cwd: Some("/home/me/src".into()), claude: Some("abc".into()), distro: None, mode: None });
    }

    #[test]
    fn resumes_in_the_same_permission_mode() {
        let id = "0b9a7c4e-1f2d-4e5a-9c3b-7d8e6f5a4b3c";
        assert_eq!(resume_command(id, Some("bypassPermissions")).unwrap(), format!("claude --resume {id} --dangerously-skip-permissions"));
        assert_eq!(resume_command(id, Some("plan")).unwrap(), format!("claude --resume {id} --permission-mode plan"));
        assert_eq!(resume_command(id, Some("default")).unwrap(), format!("claude --resume {id}"));
        assert_eq!(resume_command(id, Some("x; rm -rf ~")).unwrap(), format!("claude --resume {id}"));
        assert_eq!(resume_command(id, None).unwrap(), format!("claude --resume {id}"));
        assert!(resume_command("x; rm", None).is_none());
    }

    #[test]
    fn claude_ids() {
        assert!(valid_claude_id("0b9a7c4e-1f2d-4e5a-9c3b-7d8e6f5a4b3c"));
        assert!(!valid_claude_id("x; rm -rf ~"));
        assert!(!valid_claude_id(""));
    }
}
