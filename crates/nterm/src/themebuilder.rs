//! The visual theme builder and switcher: pick a theme from the list (it previews
//! live), change any of its 22 colors with hue / saturation / lightness sliders or a
//! hex value, and save the result as a theme of your own.

use nterm_config::Theme;
use nterm_render::{Rgba, ThemeBuilderView, ThemeCard};

/// The colors, in chip order.
pub const SLOTS: [&str; 22] = [
    "Background",
    "Foreground",
    "Cursor",
    "Selection",
    "Title & status bars",
    "Accent",
    "Black",
    "Red",
    "Green",
    "Yellow",
    "Blue",
    "Magenta",
    "Cyan",
    "White",
    "Bright black",
    "Bright red",
    "Bright green",
    "Bright yellow",
    "Bright blue",
    "Bright magenta",
    "Bright cyan",
    "Bright white",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Themes,
    Colors,
    Sliders,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// A `#rrggbb` for the selected color.
    Hex(String),
    /// The name to save the theme as.
    Name(String),
}

pub struct ThemeBuilder {
    pub names: Vec<String>,
    /// The highlighted theme in the list.
    pub selected: usize,
    /// The first visible row of the list.
    pub scroll: usize,
    /// The theme being edited, and the one it started from.
    pub theme: Theme,
    pub base: String,
    pub original: Theme,
    pub slot: usize,
    pub focus: Focus,
    pub channel: usize,
    /// The selected color as hue (0–360), saturation and lightness (0–1), kept
    /// separately so a gray keeps its hue while you drag saturation back up.
    hsl: (f32, f32, f32),
    pub input: Option<Input>,
    /// A slider being dragged with the mouse.
    pub dragging: Option<usize>,
}

impl ThemeBuilder {
    pub fn new(current: &str, theme: Theme) -> Self {
        let names = nterm_config::themes::all_names();
        let selected = names.iter().position(|n| n.eq_ignore_ascii_case(current)).unwrap_or(0);
        let mut b = Self {
            names,
            selected,
            scroll: 0,
            original: theme.clone(),
            theme,
            base: current.to_string(),
            slot: 0,
            focus: Focus::Themes,
            channel: 2,
            hsl: (0.0, 0.0, 0.0),
            input: None,
            dragging: None,
        };
        b.sync_hsl();
        b
    }

    pub fn dirty(&self) -> bool {
        self.theme != self.original
    }

    pub fn color(&self, slot: usize) -> &str {
        let t = &self.theme;
        match slot {
            0 => &t.background,
            1 => &t.foreground,
            2 => &t.cursor,
            3 => &t.selection,
            4 => &t.chrome,
            5 => &t.accent,
            i => &t.ansi[(i - 6).min(15)],
        }
    }

    pub fn set_color(&mut self, slot: usize, hex: String) {
        let t = &mut self.theme;
        let dst = match slot {
            0 => &mut t.background,
            1 => &mut t.foreground,
            2 => &mut t.cursor,
            3 => &mut t.selection,
            4 => &mut t.chrome,
            5 => &mut t.accent,
            i => &mut t.ansi[(i - 6).min(15)],
        };
        *dst = hex;
    }

    fn sync_hsl(&mut self) {
        self.hsl = rgb_to_hsl(parse(self.color(self.slot)));
    }

    /// Load the highlighted theme to edit (and preview).
    pub fn load_selected(&mut self, config: &nterm_config::ThemeConfig) {
        let Some(name) = self.names.get(self.selected).cloned() else { return };
        self.theme = config.resolve_as(&name);
        self.original = self.theme.clone();
        self.base = name;
        self.sync_hsl();
    }

    pub fn move_theme(&mut self, delta: isize, visible: usize, config: &nterm_config::ThemeConfig) {
        let n = self.names.len();
        if n == 0 {
            return;
        }
        self.selected = (self.selected as isize + delta).rem_euclid(n as isize) as usize;
        self.keep_visible(visible);
        self.load_selected(config);
    }

    pub fn keep_visible(&mut self, visible: usize) {
        let visible = visible.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + visible {
            self.scroll = self.selected + 1 - visible;
        }
    }

    pub fn select_slot(&mut self, slot: usize) {
        self.slot = slot.min(SLOTS.len() - 1);
        self.sync_hsl();
    }

    /// Arrow keys over the chips: rows of 6, 8 and 8.
    pub fn move_slot(&mut self, dx: isize, dy: isize) {
        let (row, col) = match self.slot {
            s @ 0..6 => (0, s),
            s @ 6..14 => (1, s - 6),
            s => (2, s - 14),
        };
        let width = |r: usize| if r == 0 { 6 } else { 8 };
        let row = (row as isize + dy).clamp(0, 2) as usize;
        let col = (col as isize + dx).clamp(0, width(row) as isize - 1) as usize;
        self.select_slot([0, 6, 14][row] + col);
    }

    /// Change one channel of the selected color by `delta` (hue in degrees, the
    /// others in percent).
    pub fn adjust(&mut self, channel: usize, delta: f32) {
        let (h, s, l) = &mut self.hsl;
        match channel {
            0 => *h = (*h + delta).rem_euclid(360.0),
            1 => *s = (*s + delta / 100.0).clamp(0.0, 1.0),
            _ => *l = (*l + delta / 100.0).clamp(0.0, 1.0),
        }
        self.apply_hsl();
    }

    /// Set a channel from a slider position (0–1).
    pub fn set_channel(&mut self, channel: usize, at: f32) {
        let at = at.clamp(0.0, 1.0);
        match channel {
            0 => self.hsl.0 = at * 359.9,
            1 => self.hsl.1 = at,
            _ => self.hsl.2 = at,
        }
        self.apply_hsl();
    }

    fn apply_hsl(&mut self) {
        let (h, s, l) = self.hsl;
        self.set_color(self.slot, hex(hsl_to_rgb(h, s, l)));
    }

    /// Put the selected color back as the theme had it.
    pub fn reset_slot(&mut self) {
        let original = ThemeBuilder { theme: self.original.clone(), ..Self::new("", self.original.clone()) };
        let value = original.color(self.slot).to_string();
        self.set_color(self.slot, value);
        self.sync_hsl();
    }

    /// Apply a typed `#rrggbb` (or `rgb`) to the selected color.
    pub fn set_hex(&mut self, text: &str) -> bool {
        let t = text.trim().trim_start_matches('#');
        let full = match t.len() {
            3 => t.chars().flat_map(|c| [c, c]).collect::<String>(),
            6 => t.to_string(),
            _ => return false,
        };
        if u32::from_str_radix(&full, 16).is_err() {
            return false;
        }
        self.set_color(self.slot, format!("#{}", full.to_ascii_lowercase()));
        self.sync_hsl();
        true
    }

    /// The name offered when saving: yours stays yours, a built-in gets "-custom".
    pub fn suggested_name(&self) -> String {
        if nterm_config::themes::is_builtin(&self.base) { format!("{}-custom", self.base) } else { self.base.clone() }
    }

    pub fn view(&self, visible: usize, current: &str) -> ThemeBuilderView {
        let end = (self.scroll + visible).min(self.names.len());
        let themes = self.names[self.scroll..end]
            .iter()
            .map(|n| {
                let t = if n == &self.base { self.theme.clone() } else { nterm_config::themes::load(n).unwrap_or_default() };
                let swatch = [&t.background, &t.foreground, &t.accent, &t.ansi[1], &t.ansi[2], &t.ansi[3], &t.ansi[4], &t.ansi[5], &t.ansi[6]]
                    .iter()
                    .map(|c| rgba(parse(c)))
                    .collect();
                ThemeCard { name: n.clone(), swatch, current: n.eq_ignore_ascii_case(current), custom: !nterm_config::themes::is_builtin(n) }
            })
            .collect();
        let (h, s, l) = self.hsl;
        let steps = 36;
        let stops = [
            (0..steps).map(|i| rgba(hsl_to_rgb(i as f32 * 360.0 / steps as f32, s.max(0.35), l.clamp(0.25, 0.75)))).collect(),
            (0..steps).map(|i| rgba(hsl_to_rgb(h, i as f32 / (steps - 1) as f32, l))).collect(),
            (0..steps).map(|i| rgba(hsl_to_rgb(h, s, i as f32 / (steps - 1) as f32))).collect(),
        ];
        let hints = match (&self.input, self.focus) {
            (Some(Input::Hex(_)), _) => "Type a color like #8fb4ff · Enter sets it · Esc cancels".to_string(),
            (Some(Input::Name(_)), _) => "Enter saves it as your own theme and uses it · Esc cancels".to_string(),
            (None, Focus::Themes) => "↑↓ try a theme (live) · Enter use it · Tab edit its colors\nCtrl+S save as your own · Esc close".to_string(),
            (None, Focus::Colors) => "Arrows pick a color · # type a hex value · Backspace reset it\nTab sliders · Ctrl+S save as your own · Esc close".to_string(),
            (None, Focus::Sliders) => "↑↓ hue / saturation / lightness · ←→ adjust (Shift: faster)\n# hex · Tab themes · Ctrl+S save as your own · Esc close".to_string(),
        };
        ThemeBuilderView {
            name: self.base.clone(),
            dirty: self.dirty(),
            themes,
            selected_theme: self.selected.checked_sub(self.scroll).filter(|&i| i < end - self.scroll),
            focus: match self.focus {
                Focus::Themes => 0,
                Focus::Colors => 1,
                Focus::Sliders => 2,
            },
            chips: (0..SLOTS.len()).map(|i| rgba(parse(self.color(i)))).collect(),
            selected_chip: self.slot,
            chip_label: SLOTS[self.slot].to_string(),
            chip_hex: self.color(self.slot).to_string(),
            channel: self.channel,
            values: [h / 360.0, s, l],
            value_text: [format!("{h:.0}°"), format!("{:.0}%", s * 100.0), format!("{:.0}%", l * 100.0)],
            stops,
            input: self.input.as_ref().map(|i| match i {
                Input::Hex(t) => ("Color:".to_string(), t.clone()),
                Input::Name(t) => ("Save as:".to_string(), t.clone()),
            }),
            hints,
        }
    }
}

fn parse(s: &str) -> (u8, u8, u8) {
    nterm_config::Rgb::parse(s).map_or((0, 0, 0), |c| (c.r, c.g, c.b))
}

fn hex((r, g, b): (u8, u8, u8)) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

fn rgba((r, g, b): (u8, u8, u8)) -> Rgba {
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0]
}

pub fn rgb_to_hsl((r, g, b): (u8, u8, u8)) -> (f32, f32, f32) {
    let (r, g, b) = (r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let d = max - min;
    if d < 1e-6 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h * 60.0, s, l)
}

pub fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (u8, u8, u8) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h.rem_euclid(360.0) / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r, g, b) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let to = |v: f32| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    (to(r), to(g), to(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hsl_round_trips() {
        for c in [(0x8f, 0xb4, 0xff), (0x14, 0x16, 0x1f), (0xff, 0x00, 0x00), (0x80, 0x80, 0x80), (0xfd, 0xf6, 0xe3)] {
            let (h, s, l) = rgb_to_hsl(c);
            let back = hsl_to_rgb(h, s, l);
            let close = |a: u8, b: u8| (a as i32 - b as i32).abs() <= 1;
            assert!(close(back.0, c.0) && close(back.1, c.1) && close(back.2, c.2), "{c:?} -> {back:?}");
        }
    }

    #[test]
    fn edits_colors() {
        let mut b = ThemeBuilder::new("nterm", Theme::default());
        assert!(!b.dirty());
        b.select_slot(5);
        assert!(b.set_hex("#f80"));
        assert_eq!(b.theme.accent, "#ff8800");
        assert!(b.dirty());
        b.adjust(2, -100.0);
        assert_eq!(b.theme.accent, "#000000");
        b.reset_slot();
        assert_eq!(b.theme.accent, Theme::default().accent);
        assert!(!b.set_hex("nope"));
        // Chips go 6, 8, 8; moving down from the accent lands on the last ANSI color in reach.
        b.move_slot(0, 1);
        assert_eq!(b.slot, 11);
        b.move_slot(3, 1);
        assert_eq!(b.slot, 21);
        b.set_channel(0, 0.5);
        assert_eq!(b.suggested_name(), "nterm-custom");
    }
}
