//! Built-in color themes. `[theme] name = "..."` picks one; any color set next to it
//! overrides that color.

use crate::Theme;

/// Every built-in theme, in the order the palette lists them.
pub const NAMES: &[&str] = &[
    "nterm",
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

/// Set `[theme] name` in a config file's text, keeping everything else (comments
/// included) as it was.
pub fn set_name_in(config: &str, name: &str) -> String {
    let line = format!("name = \"{name}\"");
    let mut out: Vec<String> = Vec::new();
    let mut section = String::new();
    let mut done = false;
    let mut theme_header = None;
    for l in config.lines() {
        let t = l.trim();
        if t.starts_with('[') {
            section = t.to_string();
            if section == "[theme]" {
                theme_header = Some(out.len());
            }
        } else if !done && section == "[theme]" {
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
    fn sets_the_name_keeping_the_file() {
        let commented = "# top\n[font]\nsize = 9.0\n\n[theme]\n# name = \"nterm\"   # pick one\n# foreground = \"#fff\"\n";
        assert_eq!(set_name_in(commented, "nord"), "# top\n[font]\nsize = 9.0\n\n[theme]\nname = \"nord\"\n# foreground = \"#fff\"\n");
        let set = "[theme]\nname = \"nord\"\nbackground = \"#000000\"\n";
        assert_eq!(set_name_in(set, "dracula"), "[theme]\nname = \"dracula\"\nbackground = \"#000000\"\n");
        assert_eq!(set_name_in("[theme]\nbackground = \"#000000\"\n", "ember"), "[theme]\nname = \"ember\"\nbackground = \"#000000\"\n");
        assert_eq!(set_name_in("scrollback = 5\n", "ember"), "scrollback = 5\n\n[theme]\nname = \"ember\"\n");
    }
}
