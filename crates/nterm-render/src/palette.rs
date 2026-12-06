//! Turning terminal colors (named, indexed, true color) into RGBA.

use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor};
use nterm_config::Theme;

pub type Rgba = [f32; 4];

#[derive(Clone)]
pub struct Palette {
    pub colors: [Rgba; 256],
    pub foreground: Rgba,
    pub background: Rgba,
    pub cursor: Rgba,
    pub selection: Rgba,
    pub chrome: Rgba,
    pub accent: Rgba,
}

fn rgb(r: u8, g: u8, b: u8) -> Rgba {
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0]
}

pub fn dim(c: Rgba) -> Rgba {
    [c[0] * 0.66, c[1] * 0.66, c[2] * 0.66, c[3]]
}

pub fn mix(a: Rgba, b: Rgba, t: f32) -> Rgba {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t, a[3] + (b[3] - a[3]) * t]
}

impl Palette {
    pub fn from_theme(theme: &Theme) -> Self {
        let c = |s: &str| theme.color(s).to_f32();
        let mut colors = [[0.0; 4]; 256];
        for (i, hex) in theme.ansi.iter().enumerate() {
            colors[i] = c(hex);
        }
        // 6×6×6 color cube.
        let steps = [0u8, 95, 135, 175, 215, 255];
        for i in 0..216 {
            colors[16 + i] = rgb(steps[i / 36], steps[(i / 6) % 6], steps[i % 6]);
        }
        // Grayscale ramp.
        for i in 0..24 {
            let v = 8 + 10 * i as u8;
            colors[232 + i] = rgb(v, v, v);
        }
        Self {
            colors,
            foreground: c(&theme.foreground),
            background: c(&theme.background),
            cursor: c(&theme.cursor),
            selection: c(&theme.selection),
            chrome: c(&theme.chrome),
            accent: c(&theme.accent),
        }
    }

    fn named(&self, n: NamedColor) -> Rgba {
        use NamedColor::*;
        match n {
            Foreground | BrightForeground => self.foreground,
            Background => self.background,
            Cursor => self.cursor,
            DimForeground => dim(self.foreground),
            DimBlack | DimRed | DimGreen | DimYellow | DimBlue | DimMagenta | DimCyan | DimWhite => {
                dim(self.colors[n as usize - DimBlack as usize])
            }
            _ => self.colors[(n as usize).min(255)],
        }
    }

    /// Resolve a cell color, preferring colors the program changed with OSC 4/10/11.
    pub fn resolve(&self, color: Color, overrides: &Colors) -> Rgba {
        match color {
            Color::Spec(c) => rgb(c.r, c.g, c.b),
            Color::Named(n) => match overrides[n as usize] {
                Some(c) => rgb(c.r, c.g, c.b),
                None => self.named(n),
            },
            Color::Indexed(i) => match overrides[i as usize] {
                Some(c) => rgb(c.r, c.g, c.b),
                None => self.colors[i as usize],
            },
        }
    }
}
