//! nterm configuration: TOML file, theme, fonts and shell profiles.
//!
//! The config lives at `%APPDATA%\nterm\config.toml` on Windows and
//! `~/.config/nterm/config.toml` elsewhere. Missing fields fall back to defaults,
//! so an empty file is a valid config.

mod profiles;
pub mod themes;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub use profiles::detect_profiles;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub font: FontConfig,
    pub theme: ThemeConfig,
    pub window: WindowConfig,
    pub cursor: CursorConfig,
    pub clipboard: ClipboardConfig,
    pub links: LinksConfig,
    /// Lines of scrollback history per pane.
    pub scrollback: usize,
    /// Name of the profile opened in new tabs. Defaults to the first detected profile.
    pub default_profile: Option<String>,
    /// Show WSL distros, PowerShell, cmd and Git Bash automatically.
    pub detect_profiles: bool,
    /// Extra or overriding profiles. A profile with the same name as a detected one replaces it.
    pub profiles: Vec<Profile>,
    pub status_bar: StatusBarConfig,
    pub history: HistoryConfig,
    pub notifications: NotificationsConfig,
    pub panels: PanelsConfig,
    pub claude: ClaudeConfig,
}

/// `[claude]`: how nterm starts Claude Code, and works with it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClaudeConfig {
    /// Arguments added to every agent started with Ctrl+Shift+N, each as it is:
    /// nterm quotes them for the profile's shell (see [`Profile::shell_kind`]), so
    /// that expands nothing in them.
    pub agent_args: Vec<String>,
    /// Claude's questions can be answered in the side panel. When off, a click there
    /// goes to the pane, and the hook in panes opened from then on doesn't wait.
    pub answer_questions: bool,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        Self { agent_args: Vec::new(), answer_questions: true }
    }
}

/// `[panels]`: what the side panel's tabs show.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PanelsConfig {
    /// GitHub repositories the CI tab always shows ("owner/repo"), besides those open in panes.
    pub ci_repos: Vec<String>,
    /// The CI tab also lists every repository the GitHub token sees that was
    /// pushed to in the last 30 days and has workflow runs or deployments.
    pub ci_all_repos: bool,
    /// The Runners tab counts each self-hosted runner's busy time even while it's
    /// closed (one GitHub call per organization a minute), so "today" means today.
    pub runner_minutes: bool,
    /// agent-32's control plane; "" = A32_URL, else https://app.a32.es.
    pub a32_url: String,
    /// HashiCorp Vault's address; "" = VAULT_ADDR.
    pub vault_addr: String,
}

impl Default for PanelsConfig {
    fn default() -> Self {
        Self { ci_repos: Vec::new(), ci_all_repos: true, runner_minutes: true, a32_url: String::new(), vault_addr: String::new() }
    }
}

/// Desktop notifications (Windows toasts, notify-send, macOS Notification Center).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NotificationsConfig {
    /// Show desktop notifications at all (off by default: inside nterm a toast and
    /// the tab's activity dot say the same).
    pub enabled: bool,
    /// Notify when a command that ran at least this many seconds finishes while you
    /// aren't looking at it (needs shell integration). 0 turns it off.
    pub command_seconds: u64,
    /// Notify when Claude Code finishes or needs you while nterm isn't focused.
    pub claude: bool,
    /// Let programs notify through `OSC 777;notify` and `OSC 9`.
    pub programs: bool,
    /// Flash the taskbar button while nterm isn't focused and something wants you.
    pub flash_taskbar: bool,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self { enabled: false, command_seconds: 10, claude: true, programs: true, flash_taskbar: false }
    }
}

/// Searchable on-disk history of everything printed in every pane.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HistoryConfig {
    pub enabled: bool,
    /// Delete history older than this many days.
    pub days: u64,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self { enabled: true, days: 14 }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            font: FontConfig::default(),
            theme: ThemeConfig::default(),
            window: WindowConfig::default(),
            cursor: CursorConfig::default(),
            clipboard: ClipboardConfig::default(),
            links: LinksConfig::default(),
            scrollback: 10_000,
            default_profile: None,
            detect_profiles: true,
            profiles: Vec::new(),
            status_bar: StatusBarConfig::default(),
            history: HistoryConfig::default(),
            notifications: NotificationsConfig::default(),
            panels: PanelsConfig::default(),
            claude: ClaudeConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct FontConfig {
    /// Font family names, tried in order. Missing glyphs fall back to system fonts.
    pub family: Vec<String>,
    /// Size in points (scaled by the monitor's DPI).
    pub size: f32,
    /// Line height as a multiple of the font size.
    pub line_height: f32,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            // Consolas, as Hyper draws it on Windows; JetBrains Mono ships inside nterm,
            // so the list always resolves.
            family: vec!["Consolas".into(), "JetBrains Mono".into(), "Cascadia Mono".into()],
            size: 9.0,
            line_height: 1.2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WindowConfig {
    pub width: u32,
    pub height: u32,
    /// Padding around the terminal grid, in logical pixels.
    pub padding: f32,
    /// Play the logo animation at startup.
    pub intro: bool,
    /// Reopen the last window's tabs, splits and directories at startup.
    pub restore_session: bool,
    /// When restoring, resume the Claude Code sessions that were running (`claude --resume`).
    pub restore_claude: bool,
    /// A key that shows nterm from anywhere, and hides it again (Windows), e.g.
    /// "Win+`" or "Ctrl+Alt+T". Empty turns it off.
    pub global_hotkey: String,
    /// Flash the pane on the terminal bell.
    pub visual_bell: bool,
    /// Width of the side panel (Ctrl+Shift+A / Ctrl+Shift+G), in cells.
    pub side_panel_width: usize,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self { width: 1280, height: 800, padding: 12.0, intro: false, restore_session: true, restore_claude: true, global_hotkey: "Win+`".into(), visual_bell: true, side_panel_width: 52 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClipboardConfig {
    /// Copy as soon as you finish selecting with the mouse.
    pub copy_on_select: bool,
    /// Ctrl+V pastes (when the clipboard holds text; otherwise the key goes to the app,
    /// so tools like Claude Code can still paste images). Ctrl+Shift+V always pastes.
    pub ctrl_v_paste: bool,
    /// Drop the trailing newline from a single-line paste, so it doesn't run right away.
    pub trim_paste: bool,
    /// Ask before pasting several lines into a shell that would run each one (one
    /// without bracketed paste, such as PowerShell or cmd).
    pub warn_multiline: bool,
    /// Right-click: "menu" (a context menu) or "copy-paste" (copy the selection if
    /// there is one, else paste, like the Windows console).
    pub right_click: String,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self { copy_on_select: false, ctrl_v_paste: true, trim_paste: true, warn_multiline: true, right_click: "menu".into() }
    }
}

/// Links in the output: URLs, `OSC 8` hyperlinks and file paths.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LinksConfig {
    /// Show where a link goes when the mouse rests on it.
    pub preview: bool,
    /// Treat file paths that exist (`src/app.rs:12:5`) as links.
    pub file_paths: bool,
    /// Opens files: empty picks VS Code when it's installed, else the system's default
    /// app. Otherwise a command with `{file}`, `{line}` and `{col}`, such as
    /// `"subl {file}:{line}:{col}"`.
    pub editor: String,
}

impl Default for LinksConfig {
    fn default() -> Self {
        Self { preview: true, file_paths: true, editor: String::new() }
    }
}

/// Both off by default: a plain, steady cursor like Hyper's.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CursorConfig {
    /// Blink while you type; goes solid after a few seconds idle.
    pub blink: bool,
    /// Glide between positions instead of jumping.
    pub smooth: bool,
}


#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct StatusBarConfig {
    pub enabled: bool,
    /// How often CPU/memory figures refresh, in milliseconds.
    pub refresh_ms: u64,
    /// Show your Claude plan's weekly usage, read with Claude Code's login.
    pub claude_usage: bool,
    /// Show the key combination you just pressed.
    pub keys: bool,
}

impl Default for StatusBarConfig {
    fn default() -> Self {
        Self { enabled: true, refresh_ms: 1000, claude_usage: true, keys: true }
    }
}

/// `[theme]`: a theme by name; a built-in one can have any of its colors overridden.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ThemeConfig {
    /// One of [`themes::NAMES`], or a theme saved in `themes/`.
    pub name: String,
    pub foreground: Option<String>,
    pub background: Option<String>,
    pub cursor: Option<String>,
    pub selection: Option<String>,
    pub chrome: Option<String>,
    pub accent: Option<String>,
    pub ansi: Option<[String; 16]>,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self { name: "nterm".into(), foreground: None, background: None, cursor: None, selection: None, chrome: None, accent: None, ansi: None }
    }
}

impl ThemeConfig {
    /// The colors to draw with: the named theme (nterm's if unknown) plus overrides.
    pub fn resolve(&self) -> Theme {
        self.resolve_as(&self.name)
    }

    /// The colors for another theme: a built-in one with this config's overrides, or
    /// one of yours as it was saved.
    pub fn resolve_as(&self, name: &str) -> Theme {
        if !themes::is_builtin(name)
            && let Some(t) = themes::custom(name) {
                return t;
            }
        let mut t = themes::builtin(name).unwrap_or_default();
        let set = |dst: &mut String, src: &Option<String>| {
            if let Some(s) = src.as_ref().filter(|s| Rgb::parse(s).is_some()) {
                *dst = s.clone();
            }
        };
        set(&mut t.foreground, &self.foreground);
        set(&mut t.background, &self.background);
        set(&mut t.cursor, &self.cursor);
        set(&mut t.selection, &self.selection);
        set(&mut t.chrome, &self.chrome);
        set(&mut t.accent, &self.accent);
        if let Some(ansi) = &self.ansi {
            for (dst, src) in t.ansi.iter_mut().zip(ansi) {
                set(dst, &Some(src.clone()));
            }
        }
        t
    }
}

/// Colors as `#rrggbb` strings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Theme {
    pub foreground: String,
    pub background: String,
    pub cursor: String,
    pub selection: String,
    /// Tab bar / status bar background.
    pub chrome: String,
    /// Accent color for the active tab and progress bars.
    pub accent: String,
    /// The 16 ANSI colors: 8 normal followed by 8 bright.
    pub ansi: [String; 16],
}

impl Default for Theme {
    fn default() -> Self {
        // nterm's default dark theme.
        let ansi = [
            "#1d202f", "#f7768e", "#9ece6a", "#e0af68", "#7aa2f7", "#bb9af7", "#7dcfff", "#c0caf5",
            "#414868", "#ff8fa3", "#b9f27c", "#ffc777", "#8db0ff", "#c7a9ff", "#a4daff", "#e6ebff",
        ]
        .map(String::from);
        Self {
            foreground: "#c8d0e8".into(),
            background: "#14161f".into(),
            cursor: "#8fb4ff".into(),
            selection: "#2e3a5c".into(),
            chrome: "#0d0f15".into(),
            accent: "#8fb4ff".into(),
            ansi,
        }
    }
}

/// A shell that can be opened in a tab.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Profile {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: HashMap<String, String>,
    /// Where the profile came from; not read from the config file.
    #[serde(skip)]
    pub kind: ProfileKind,
}

impl Profile {
    /// The kind of shell that reads what is typed: for the user's own profiles, whose
    /// `kind` doesn't say, it goes by the program.
    pub fn shell_kind(&self) -> ProfileKind {
        if self.kind != ProfileKind::User {
            return self.kind;
        }
        // Windows paths have both separators, and quotes at times.
        let program = self.command.trim_matches('"').rsplit(['/', '\\']).next().unwrap_or_default().to_ascii_lowercase();
        match program.strip_suffix(".exe").unwrap_or(&program) {
            "wsl" | "debian" => ProfileKind::Wsl,
            distro if distro.starts_with("ubuntu") => ProfileKind::Wsl,
            "pwsh" | "powershell" => ProfileKind::PowerShell,
            "cmd" => ProfileKind::Cmd,
            "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh" => if cfg!(windows) { ProfileKind::GitBash } else { ProfileKind::Unix },
            _ => ProfileKind::User,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProfileKind {
    #[default]
    User,
    PowerShell,
    Cmd,
    GitBash,
    Wsl,
    Unix,
}

/// RGB color parsed from the theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().trim_start_matches('#');
        if s.len() != 6 {
            return None;
        }
        let v = u32::from_str_radix(s, 16).ok()?;
        Some(Self { r: (v >> 16) as u8, g: (v >> 8) as u8, b: v as u8 })
    }

    pub fn to_f32(self) -> [f32; 4] {
        [self.r as f32 / 255.0, self.g as f32 / 255.0, self.b as f32 / 255.0, 1.0]
    }
}

impl Theme {
    pub fn color(&self, s: &str) -> Rgb {
        Rgb::parse(s).unwrap_or(Rgb { r: 255, g: 0, b: 255 })
    }
}

impl Config {
    pub fn path() -> PathBuf {
        dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("nterm").join("config.toml")
    }

    /// Load the config, writing a commented default file on first run.
    pub fn load() -> Result<Self> {
        let path = Self::path();
        if !path.exists() {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).ok();
            }
            std::fs::write(&path, DEFAULT_CONFIG).ok();
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Switch to a built-in theme by writing its name into the config file
    /// (which is then reloaded like any other edit).
    pub fn save_theme_name(name: &str) -> Result<()> {
        let path = Self::path();
        let text = std::fs::read_to_string(&path).unwrap_or_else(|_| DEFAULT_CONFIG.to_string());
        std::fs::write(&path, themes::set_name_in(&text, name)).with_context(|| format!("writing {}", path.display()))
    }

    pub fn modified() -> Option<SystemTime> {
        std::fs::metadata(Self::path()).and_then(|m| m.modified()).ok()
    }

    /// Detected profiles merged with the user's own, user profiles winning on name clashes.
    pub fn all_profiles(&self) -> Vec<Profile> {
        let mut out = if self.detect_profiles { detect_profiles() } else { Vec::new() };
        for p in &self.profiles {
            match out.iter_mut().find(|d| d.name == p.name) {
                Some(existing) => *existing = p.clone(),
                None => out.push(p.clone()),
            }
        }
        if out.is_empty() {
            out.push(profiles::fallback_profile());
        }
        out
    }

    pub fn default_profile_index(&self, profiles: &[Profile]) -> usize {
        self.default_profile
            .as_ref()
            .and_then(|name| profiles.iter().position(|p| &p.name == name))
            .unwrap_or(0)
    }
}

const DEFAULT_CONFIG: &str = r##"# nterm configuration. Saved changes apply live.
# Every setting is optional; delete a line to get the default back.

# scrollback = 10000              # lines per pane; 10000 lines of 200 columns take 48 MB
# default_profile = "Ubuntu"      # a profile name; see the profile menu (Ctrl+Shift+P)
# detect_profiles = true          # PowerShell, cmd, Git Bash and every WSL distro

[font]
# family = ["Consolas", "JetBrains Mono", "Cascadia Mono"]   # JetBrains Mono is built in
# size = 9.0       # points; Ctrl+= / Ctrl+- zoom
# line_height = 1.2

[window]
# width = 1280
# height = 800
# padding = 12.0
# intro = false     # logo animation at startup (any key skips it)
# restore_session = true   # reopen the last window's tabs, splits and directories
# restore_claude = true    # ...and resume the Claude Code sessions running in them
# global_hotkey = "Win+`"  # show / hide nterm from anywhere (Windows); "" turns it off
# visual_bell = true       # flash the pane on the bell
# side_panel_width = 52    # cells; the side panel (agents, git, CI, ...)

[cursor]
# blink = false
# smooth = false    # glide between positions

[clipboard]
# copy_on_select = false
# ctrl_v_paste = true   # Ctrl+V pastes text; Ctrl+Shift+V always does
# trim_paste = true     # a single pasted line doesn't run until you press Enter
# warn_multiline = true # ask before pasting several lines into PowerShell or cmd
# right_click = "menu"  # or "copy-paste": copy the selection, else paste

[links]
# preview = true       # show where a link goes when the mouse rests on it
# file_paths = true    # paths like src/app.rs:12:5 are links too (when the file exists)
# editor = ""          # "" = VS Code if installed, else the default app; or "subl {file}:{line}:{col}"

[status_bar]
# enabled = true
# refresh_ms = 1000
# claude_usage = true   # weekly Claude plan usage, read with Claude Code's own login
# keys = true           # the key combination you just pressed, such as Ctrl+Shift+S; never plain typing

[panels]
# ci_repos = ["owner/repo"]   # the CI tab always shows these, besides the repos open in panes
# ci_all_repos = true         # and every repo your GitHub token sees, pushed to in the last 30 days
# runner_minutes = true       # Runners tab: count runners' busy time in the background too
# a32_url = ""                # agent-32 control plane (default: A32_URL, else https://app.a32.es)
# vault_addr = ""             # HashiCorp Vault (default: VAULT_ADDR); the token is VAULT_TOKEN or ~/.vault-token

[claude]
# agent_args = ["--model", "opus"]   # added to every agent started with Ctrl+Shift+N; none by default
# answer_questions = true            # answer Claude's questions in the side panel; false: only in the pane.
                                     # Turned on again, it works in tabs opened from then on

[history]
# enabled = true    # keep a searchable text log of every pane (Ctrl+Shift+F, then Tab)
# days = 14

[notifications]
# enabled = false         # desktop notifications (Windows toasts); the rest only apply when on
# command_seconds = 10    # a command that ran this long finished while you were elsewhere
# claude = true           # Claude Code finished or needs you, while nterm isn't focused
# programs = true         # programs may notify (OSC 777;notify, OSC 9)
# flash_taskbar = false   # flash the taskbar button while nterm isn't focused

[theme]
# name = "nterm"   # or hyper, midnight, ember, tokyo-night, catppuccin-mocha, dracula, gruvbox-dark, nord, solarized-light
#                  # or one you saved in the theme builder (Ctrl+Shift+,), kept in themes/ next
#                  # to this file. Colors below override a built-in theme's.
# foreground = "#c8d0e8"
# background = "#14161f"
# chrome     = "#0d0f15"   # title bar and status bar
# cursor     = "#8fb4ff"
# selection  = "#2e3a5c"
# accent     = "#8fb4ff"

# Add your own shells:
# [[profiles]]
# name = "Dev box"
# command = "ssh"
# args = ["dev.example.com"]
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_is_default() {
        let c: Config = toml::from_str("").unwrap();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn default_config_file_parses() {
        let c: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn questions_can_be_answered_unless_turned_off() {
        let on = |text: &str| toml::from_str::<Config>(text).unwrap().claude.answer_questions;
        assert!(on("") && on("[claude]\nagent_args = [\"--model\", \"opus\"]"));
        assert!(!on("[claude]\nanswer_questions = false"));
    }

    #[test]
    fn your_own_profiles_have_the_kind_of_their_program() {
        let c: Config = toml::from_str("[[profiles]]\nname = \"Ubuntu\"\ncommand = \"wsl.exe\"\nargs = [\"-d\", \"Ubuntu\"]").unwrap();
        assert_eq!((c.profiles[0].kind, c.profiles[0].shell_kind()), (ProfileKind::User, ProfileKind::Wsl));
        let kind = |command: &str| Profile { command: command.into(), ..Default::default() }.shell_kind();
        assert_eq!(kind(r"C:\Windows\System32\WSL.exe"), ProfileKind::Wsl);
        assert_eq!(kind("ubuntu2404.exe"), ProfileKind::Wsl);
        assert_eq!(kind(r"C:\Program Files\PowerShell\7\pwsh.exe"), ProfileKind::PowerShell);
        assert_eq!(kind("cmd"), ProfileKind::Cmd);
        let posix = if cfg!(windows) { ProfileKind::GitBash } else { ProfileKind::Unix };
        assert_eq!([r"C:\Program Files\Git\bin\bash.exe", "/usr/bin/zsh"].map(kind), [posix; 2]);
        assert_eq!(kind("ssh"), ProfileKind::User);
        // A detected one is what it was detected as.
        assert_eq!(Profile { command: "bash".into(), kind: ProfileKind::Wsl, ..Default::default() }.shell_kind(), ProfileKind::Wsl);
    }

    #[test]
    fn parses_hex() {
        assert_eq!(Rgb::parse("#ff8000"), Some(Rgb { r: 255, g: 128, b: 0 }));
        assert_eq!(Rgb::parse("nope"), None);
    }
}
