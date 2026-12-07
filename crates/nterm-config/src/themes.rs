//! Color themes: the built-in ones, and your own (made in the theme builder) as
//! `themes/<name>.toml` next to config.toml. `[theme] name = "..."` picks one; for a
//! built-in theme, any color set next to it overrides that color.

use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::{Config, Theme};

/// Every built-in theme, in the order the palette lists them.
pub const NAMES: &[&str] = &[
    "nterm",
    "hyper",
    "midnight",
    "ember",
    "tokyo-night",
    "catppuccin-mocha",
    "dracula",
    "gruvbox-dark",
    "nord",
    "solarized-light",
];

pub fn builtin(name: &str) -> Option<Theme> {
    let t = |fg: &str, bg: &str, chrome: &str, cursor: &str, selection: &str, accent: &str, ansi: [&str; 16]| Theme {
        foreground: fg.into(),
        background: bg.into(),
        chrome: chrome.into(),
        cursor: cursor.into(),
        selection: selection.into(),
        accent: accent.into(),
        ansi: ansi.map(String::from),
    };
    Some(match name.to_ascii_lowercase().replace([' ', '_'], "-").as_str() {
        "nterm" | "default" => Theme::default(),
        // Hyper's stock colors: black, white text, the pink cursor and selection
        // (rgba(248,28,229) at 0.8 and 0.3 over black).
        "hyper" => t(
            "#ffffff", "#000000", "#000000", "#f81ce5", "#4a0845", "#f81ce5",
            [
                "#000000", "#c51e14", "#1dc121", "#c7c329", "#0a2fc4", "#c839c5", "#20c5c6", "#c7c7c7",
                "#686868", "#fd6f6b", "#67f86f", "#fffa72", "#6a76fb", "#fd7cfc", "#68fdfe", "#ffffff",
            ],
        ),
        // A deeper, cooler nterm with a cyan accent.
        "midnight" => t(
            "#cdd6f0", "#0b0e17", "#07090f", "#5ee1ff", "#1c2a44", "#5ee1ff",
            [
                "#151a28", "#ff6b8b", "#7ee08a", "#ffd479", "#6aa8ff", "#c792ff", "#5ee1ff", "#c9d4f2",
                "#3a4466", "#ff8fa8", "#a2f0ab", "#ffe3a3", "#93c0ff", "#d8b0ff", "#93ecff", "#eef3ff",
            ],
        ),
        // Warm browns with an orange accent.
        "ember" => t(
            "#e8d8c8", "#1a1512", "#120e0c", "#ffb37a", "#3d2c22", "#ff9e57",
            [
                "#2a211c", "#ef6f6c", "#a7c080", "#f2b45a", "#7fa7d9", "#d699b6", "#83c0b0", "#d8c8b8",
                "#5a4a40", "#ff8a85", "#c2dc9a", "#ffcb7a", "#9cc0f0", "#eab3cc", "#a0dccb", "#f5ece2",
            ],
        ),
        "tokyo-night" => t(
            "#c0caf5", "#1a1b26", "#16161e", "#c0caf5", "#283457", "#7aa2f7",
            [
                "#15161e", "#f7768e", "#9ece6a", "#e0af68", "#7aa2f7", "#bb9af7", "#7dcfff", "#a9b1d6",
                "#414868", "#f7768e", "#9ece6a", "#e0af68", "#7aa2f7", "#bb9af7", "#7dcfff", "#c0caf5",
            ],
        ),
        "catppuccin-mocha" => t(
            "#cdd6f4", "#1e1e2e", "#181825", "#f5e0dc", "#3b3d52", "#cba6f7",
            [
                "#45475a", "#f38ba8", "#a6e3a1", "#f9e2af", "#89b4fa", "#f5c2e7", "#94e2d5", "#bac2de",
                "#585b70", "#f38ba8", "#a6e3a1", "#f9e2af", "#89b4fa", "#f5c2e7", "#94e2d5", "#a6adc8",
            ],
        ),
        "dracula" => t(
            "#f8f8f2", "#282a36", "#21222c", "#f8f8f2", "#44475a", "#bd93f9",
            [
                "#21222c", "#ff5555", "#50fa7b", "#f1fa8c", "#bd93f9", "#ff79c6", "#8be9fd", "#f8f8f2",
                "#6272a4", "#ff6e6e", "#69ff94", "#ffffa5", "#d6acff", "#ff92df", "#a4ffff", "#ffffff",
            ],
        ),
        "gruvbox-dark" => t(
            "#ebdbb2", "#282828", "#1d2021", "#ebdbb2", "#504945", "#fe8019",
            [
                "#282828", "#cc241d", "#98971a", "#d79921", "#458588", "#b16286", "#689d6a", "#a89984",
                "#928374", "#fb4934", "#b8bb26", "#fabd2f", "#83a598", "#d3869b", "#8ec07c", "#ebdbb2",
            ],
        ),
        "nord" => t(
            "#d8dee9", "#2e3440", "#242933", "#d8dee9", "#434c5e", "#88c0d0",
            [
                "#3b4252", "#bf616a", "#a3be8c", "#ebcb8b", "#81a1c1", "#b48ead", "#88c0d0", "#e5e9f0",
                "#4c566a", "#bf616a", "#a3be8c", "#ebcb8b", "#81a1c1", "#b48ead", "#8fbcbb", "#eceff4",
            ],
        ),
        "solarized-light" => t(
            "#586e75", "#fdf6e3", "#eee8d5", "#586e75", "#e3dcc6", "#268bd2",
            [
                "#073642", "#dc322f", "#859900", "#b58900", "#268bd2", "#d33682", "#2aa198", "#eee8d5",
                "#002b36", "#cb4b16", "#586e75", "#657b83", "#839496", "#6c71c4", "#93a1a1", "#fdf6e3",
            ],
        ),
        _ => return None,
    })
}

/// Where your own themes live.
pub fn dir() -> PathBuf {
    Config::path().parent().map(|p| p.join("themes")).unwrap_or_else(|| PathBuf::from("themes"))
}

/// A theme name as a file name: lowercase letters, digits and dashes.
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Your own themes, by name, sorted.
pub fn custom_names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            (p.extension()? == "toml").then(|| p.file_stem()?.to_str().map(str::to_string))?
        })
        .filter(|n| !NAMES.contains(&n.as_str()))
        .collect();
    names.sort();
    names
}

/// Built-in themes, then yours.
pub fn all_names() -> Vec<String> {
    NAMES.iter().map(|s| s.to_string()).chain(custom_names()).collect()
}

/// One of your themes, read from its file (missing colors come from nterm's theme).
pub fn custom(name: &str) -> Option<Theme> {
    let text = std::fs::read_to_string(dir().join(format!("{}.toml", slug(name)))).ok()?;
    toml::from_str(&text).ok()
}

pub fn is_builtin(name: &str) -> bool {
    builtin(name).is_some()
}

/// A built-in theme or one of yours.
pub fn load(name: &str) -> Option<Theme> {
    builtin(name).or_else(|| custom(name))
}

/// Save a theme of your own; returns its name as saved.
pub fn save_custom(name: &str, theme: &Theme) -> Result<String> {
    let name = slug(name);
    anyhow::ensure!(!name.is_empty(), "the theme needs a name");
    anyhow::ensure!(!NAMES.contains(&name.as_str()), "{name} is a built-in theme; pick another name");
    let path = dir().join(format!("{name}.toml"));
    std::fs::create_dir_all(dir()).ok();
    let body = toml::to_string(theme).context("encoding the theme")?;
    std::fs::write(&path, format!("# nterm theme \"{name}\", made in the theme builder (Ctrl+Shift+,)\n{body}")).with_context(|| format!("writing {}", path.display()))?;
    Ok(name)
}

/// Set `[theme] name` in a config file's text, keeping everything else (comments
/// included) as it was.
pub fn set_name_in(config: &str, name: &str) -> String {
    let line = format!("name = \"{name}\"");
    let mut out: Vec<String> = Vec::new();
    let mut section = String::new();
    let mut done = false;
    let mut theme_header = None;
    // Past a commented-out header like `# [[profiles]]`, a commented `# name = ...`
    // belongs to that example, not to the theme.
    let mut in_example = false;
    for l in config.lines() {
        let t = l.trim();
        if t.starts_with('[') {
            section = t.to_string();
            in_example = false;
            if section == "[theme]" {
                theme_header = Some(out.len());
            }
        } else if t.trim_start_matches('#').trim_start().starts_with('[') {
            in_example = true;
        } else if !done && section == "[theme]" && !(in_example && t.starts_with('#')) {
            let key = t.trim_start_matches('#').trim_start();
            let is_name = key.strip_prefix("name").is_some_and(|r| r.trim_start().starts_with('='));
            // A commented-out `# name = ...` is replaced too, but only an uncommented one counts as set.
            if is_name && (!t.starts_with('#') || key.contains('"')) {
                out.push(line.clone());
                done = true;
                continue;
            }
        }
        out.push(l.to_string());
    }
    if !done {
        match theme_header {
            Some(i) => out.insert(i + 1, line),
            None => {
                if out.last().is_some_and(|l| !l.trim().is_empty()) {
                    out.push(String::new());
                }
                out.push("[theme]".into());
                out.push(line);
            }
        }
    }
    let mut text = out.join("\n");
    if config.ends_with('\n') || config.is_empty() {
        text.push('\n');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_theme_parses() {
        for name in NAMES {
            let t = builtin(name).unwrap();
            for c in [&t.foreground, &t.background, &t.chrome, &t.cursor, &t.selection, &t.accent].into_iter().chain(&t.ansi) {
                assert!(c.len() == 7 && c.starts_with('#') && u32::from_str_radix(&c[1..], 16).is_ok(), "{name}: {c}");
            }
        }
        assert!(builtin("Tokyo Night").is_some());
        assert!(builtin("nope").is_none());
    }

    #[test]
    fn theme_files_round_trip() {
        let t = builtin("dracula").unwrap();
        let text = toml::to_string(&t).unwrap();
        assert_eq!(toml::from_str::<Theme>(&text).unwrap(), t);
        assert_eq!(slug(" My Cool_Theme! "), "my-cool-theme");
        assert_eq!(slug("!!"), "");
    }

    #[test]
    fn sets_the_name_keeping_the_file() {
        let commented = "# top\n[font]\nsize = 9.0\n\n[theme]\n# name = \"nterm\"   # pick one\n# foreground = \"#fff\"\n";
        assert_eq!(set_name_in(commented, "nord"), "# top\n[font]\nsize = 9.0\n\n[theme]\nname = \"nord\"\n# foreground = \"#fff\"\n");
        let set = "[theme]\nname = \"nord\"\nbackground = \"#000000\"\n";
        assert_eq!(set_name_in(set, "dracula"), "[theme]\nname = \"dracula\"\nbackground = \"#000000\"\n");
        assert_eq!(set_name_in("[theme]\nbackground = \"#000000\"\n", "ember"), "[theme]\nname = \"ember\"\nbackground = \"#000000\"\n");
        assert_eq!(set_name_in("scrollback = 5\n", "ember"), "scrollback = 5\n\n[theme]\nname = \"ember\"\n");
        // The commented profile example under [theme] is left alone.
        let example = "[theme]\n# accent = \"#fff\"\n\n# [[profiles]]\n# name = \"My server\"\n";
        assert_eq!(set_name_in(example, "nord"), "[theme]\nname = \"nord\"\n# accent = \"#fff\"\n\n# [[profiles]]\n# name = \"My server\"\n");
    }
}
