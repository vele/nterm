//! The startup animation: a pixel logo that assembles itself, a light sweep, a ripple
//! through a dot grid, and a tagline that decodes out of noise. Any key skips it.

use crate::atlas::{GlyphCache, GlyphKey};
use crate::palette::{Palette, Rgba, mix};
use crate::view::{CLAUDE_COLOR, Layers, Layout, Rect, glow, glyph, rect, rrect, text_width, with_alpha};

/// How long the intro runs, in seconds.
pub const INTRO_SECONDS: f32 = 2.6;

const TAGLINE: &str = "terminal for humans and their agents";

/// 5×7 pixel letters for "❯ nterm".
const LOGO: [&[&str; 7]; 6] = [
    &["X....", ".X...", "..X..", "...X.", "..X..", ".X...", "X...."],
    &[".....", ".....", "XXXX.", "X...X", "X...X", "X...X", "X...X"],
    &[".X...", ".X...", "XXXX.", ".X...", ".X...", ".X..X", "..XX."],
    &[".....", ".....", ".XXX.", "X...X", "XXXXX", "X....", ".XXXX"],
    &[".....", ".....", "X.XX.", "XX..X", "X....", "X....", "X...."],
    &[".....", ".....", "XX.X.", "X.X.X", "X.X.X", "X.X.X", "X.X.X"],
];
const NOISE: &[char] = &['░', '▒', '▓', '▖', '▗', '▘', '▝', '▚', '▞', '#', '%', '&', '*', '+', '=', '<', '>', '/', '\\', '0', '1'];

fn hash(n: u32) -> f32 {
    let mut x = n.wrapping_mul(0x9E37_79B9) ^ 0x85EB_CA6B;
    x ^= x >> 15;
    x = x.wrapping_mul(0x2C1B_3C6D);
    x ^= x >> 12;
    (x & 0xFFFF) as f32 / 65535.0
}

fn clamp01(x: f32) -> f32 {
    x.clamp(0.0, 1.0)
}

fn ease_out_cubic(x: f32) -> f32 {
    1.0 - (1.0 - x).powi(3)
}

fn ease_out_back(x: f32) -> f32 {
    let c1 = 1.70158;
    let c3 = c1 + 1.0;
    1.0 + c3 * (x - 1.0).powi(3) + c1 * (x - 1.0).powi(2)
}

fn gradient(stops: &[Rgba], x: f32) -> Rgba {
    let x = clamp01(x) * (stops.len() - 1) as f32;
    let i = (x.floor() as usize).min(stops.len() - 2);
    mix(stops[i], stops[i + 1], x - i as f32)
}

/// Pixels of the logo as (column, row) in a 37×7 grid.
fn logo_pixels() -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut x0 = 0;
    for (i, letter) in LOGO.iter().enumerate() {
        for (row, line) in letter.iter().enumerate() {
            for (col, c) in line.chars().enumerate() {
                if c == 'X' {
                    out.push((x0 + col, row));
                }
            }
        }
        x0 += if i == 0 { 7 } else { 6 };
    }
    out
}

pub(crate) fn paint_intro(layers: &mut Layers, cache: &mut GlyphCache, palette: &Palette, layout: &Layout, t: f32) {
    let s = layout.scale;
    let (w, h) = (layout.width, layout.height);
    // Fade everything out over the last half second.
    let out = 1.0 - clamp01((t - (INTRO_SECONDS - 0.55)) / 0.55);
    let out = out * out * (3.0 - 2.0 * out);
    if out <= 0.0 {
        return;
    }
    let bg = mix(palette.chrome, palette.background, 0.5);
    rect(&mut layers.overlay_bg, Rect { x: 0.0, y: 0.0, w, h }, with_alpha(bg, out));

    let cols = 37.0;
    let px = (w * 0.42 / cols).min(h * 0.16 / 7.0).max(4.0 * s).round();
    let logo_w = cols * px;
    let lift = (1.0 - out) * px * 2.0;
    let x0 = ((w - logo_w) / 2.0).round();
    let y0 = (h * 0.40 - 3.5 * px - lift).round();
    let (cx, cy) = (w / 2.0, y0 + 3.5 * px);

    // Dot grid with a ripple that leaves the logo as it lands.
    let gap = (26.0 * s).round();
    let dot = (2.0 * s).round().max(1.0);
    let ripple_r = (t - 0.55).max(0.0) * w * 0.75;
    let grid_in = clamp01(t / 0.6);
    let mut y = (h % gap) / 2.0;
    while y < h {
        let mut x = (w % gap) / 2.0;
        while x < w {
            let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
            let wave = (1.0 - ((d - ripple_r).abs() / (60.0 * s))).max(0.0) * (1.0 - clamp01(ripple_r / w));
            let a = (0.05 + 0.45 * wave) * grid_in * out;
            if a > 0.01 {
                let c = mix(palette.foreground, palette.accent, wave);
                rect(&mut layers.overlay_bg, Rect { x, y, w: dot, h: dot }, with_alpha(c, a));
            }
            x += gap;
        }
        y += gap;
    }

    // Glow behind the logo.
    let glow_in = clamp01((t - 0.5) / 0.6) * (0.85 + 0.15 * (t * 4.0).sin());
    let soft = px * 5.0;
    glow(
        &mut layers.overlay_bg,
        Rect { x: x0 - soft, y: y0 - soft, w: logo_w + 2.0 * soft, h: 7.0 * px + 2.0 * soft },
        with_alpha(mix(palette.accent, CLAUDE_COLOR, 0.35), 0.16 * glow_in * out),
        soft,
    );

    // Logo pixels drop in, left to right, then a light sweep runs across.
    let stops = [palette.accent, [0.769, 0.608, 0.961, 1.0], CLAUDE_COLOR];
    let sweep = (t - 0.95) / 0.5;
    let sweep_x = -4.0 + sweep * (cols + 8.0);
    for (i, &(col, row)) in logo_pixels().iter().enumerate() {
        let delay = 0.08 + col as f32 * 0.016 + hash(i as u32) * 0.12;
        let p = clamp01((t - delay) / 0.4);
        if p <= 0.0 {
            continue;
        }
        let scale = ease_out_back(p).max(0.0);
        let fall = (1.0 - ease_out_cubic(p)) * px * 3.0;
        let mut color = gradient(&stops, col as f32 / cols);
        if (0.0..=1.0).contains(&sweep) {
            let near = (1.0 - (col as f32 - sweep_x).abs() / 3.0).max(0.0);
            color = mix(color, [1.0, 1.0, 1.0, 1.0], near * 0.75);
        }
        let size = px * 0.84 * scale;
        let px_x = x0 + col as f32 * px + (px - size) / 2.0;
        let px_y = y0 + row as f32 * px + (px - size) / 2.0 - fall;
        rrect(
            &mut layers.overlay_fg,
            Rect { x: px_x, y: px_y, w: size, h: size },
            with_alpha(color, clamp01(p * 2.5) * out),
            size * 0.28,
        );
    }

    // Tagline decodes out of noise.
    let cw = layout.cell_w;
    let tw = text_width(cache, TAGLINE);
    let tx = ((w - tw) / 2.0).round();
    let ty = (y0 + 7.0 * px + px * 2.2).round();
    let frame = (t * 20.0) as u32;
    for (i, c) in TAGLINE.chars().enumerate() {
        let start = 0.7 + i as f32 * 0.018;
        if t < start || c == ' ' {
            continue;
        }
        let settled = t > start + 0.22;
        let ch = if settled { c } else { NOISE[(hash(i as u32 * 31 + frame) * NOISE.len() as f32) as usize % NOISE.len()] };
        let color = if settled { mix(bg, palette.foreground, 0.72) } else { mix(bg, palette.accent, 0.6) };
        glyph(&mut layers.overlay_fg, cache, tx + i as f32 * cw, ty, GlyphKey { c: ch, bold: false, italic: false }, with_alpha(color, out));
    }

    // Version, quietly, near the bottom.
    let v = concat!("v", env!("CARGO_PKG_VERSION"), "  ·  any key to skip");
    let vw = text_width(cache, v);
    let vy = (h - layout.cell_h * 2.5).round();
    let va = clamp01((t - 1.0) / 0.4) * out * 0.35;
    let mut vx = ((w - vw) / 2.0).round();
    for c in v.chars() {
        glyph(&mut layers.overlay_fg, cache, vx, vy, GlyphKey { c, bold: false, italic: false }, with_alpha(palette.foreground, va));
        vx += cw;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logo_fits_its_grid() {
        let px = logo_pixels();
        assert!(px.iter().all(|&(c, r)| c < 37 && r < 7));
        assert!(px.len() > 60, "{} pixels", px.len());
    }
}
