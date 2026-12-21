//! Glyph rasterization (cosmic-text + swash) into one RGBA texture atlas.
//!
//! The top-left 4×4 texels are solid white, so plain rectangles are drawn as
//! "glyphs" sampling that patch; everything goes through one pipeline.

use std::collections::HashMap;

use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, PhysicalGlyph, Shaping, Style, SwashCache, SwashContent, SwashImage, Weight,
};

pub const ATLAS_SIZE: u32 = 2048;

/// JetBrains Mono (SIL Open Font License, see fonts/OFL.txt).
const BUNDLED_FONTS: [&[u8]; 4] = [
    include_bytes!("../fonts/JetBrainsMono-Regular.ttf"),
    include_bytes!("../fonts/JetBrainsMono-Bold.ttf"),
    include_bytes!("../fonts/JetBrainsMono-Italic.ttf"),
    include_bytes!("../fonts/JetBrainsMono-BoldItalic.ttf"),
];
const WHITE: u32 = 4;
const GAP: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    pub c: char,
    pub bold: bool,
    pub italic: bool,
}

impl GlyphKey {
    /// Where an ASCII character sits in the lookup table; everything else is hashed.
    fn ascii_slot(self) -> Option<usize> {
        self.c.is_ascii().then_some(self.c as usize | (self.bold as usize) << 7 | (self.italic as usize) << 8)
    }
}

/// Slots in the ASCII table: 128 characters, each plain, bold, italic and both.
const ASCII_SLOTS: usize = 512;

/// A rasterized glyph positioned relative to the top-left of its cell.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Glyph {
    pub uv: [f32; 4], // x, y, w, h in texels
    pub offset: [f32; 2],
    pub size: [f32; 2],
    pub colored: bool,
}

pub struct CellMetrics {
    pub width: f32,
    pub height: f32,
    /// Baseline distance from the top of the cell.
    pub baseline: f32,
    pub font_px: f32,
}

pub struct GlyphCache {
    pub font_system: FontSystem,
    swash: SwashCache,
    buffer: Buffer,
    family: Option<String>,
    /// The weight the family's bold face actually declares; cosmic-text matches weights
    /// exactly, and not every "Bold" file says 700 (JetBrains Mono's says 558).
    bold_weight: Weight,
    /// A monochrome symbol font for dingbats (✳ ✻ ➜ …) that would otherwise fall back to
    /// a color emoji font: Claude Code's spinner uses them.
    symbol_family: Option<String>,
    glyphs: HashMap<GlyphKey, Option<Glyph>>,
    /// The same for ASCII, which is most of any screen: indexing is much cheaper than
    /// hashing. The outer `None` is "not looked up yet", the inner one "nothing to draw".
    ascii: [Option<Option<Glyph>>; ASCII_SLOTS],
    pub metrics: CellMetrics,
    // Shelf packer state.
    shelf_x: u32,
    shelf_y: u32,
    shelf_h: u32,
    /// Texel uploads waiting for the GPU: (x, y, w, h, rgba).
    pub pending: Vec<(u32, u32, u32, u32, Vec<u8>)>,
    /// Set when the atlas filled up and was cleared; the frame must be rebuilt.
    pub overflowed: bool,
}

impl GlyphCache {
    pub fn new(families: &[String], font_px: f32, line_height: f32) -> Self {
        let mut font_system = FontSystem::new();
        // Bundled so nterm looks the same everywhere, even without fonts installed.
        for data in BUNDLED_FONTS {
            font_system.db_mut().load_font_data(data.to_vec());
        }
        let family = pick_family(&font_system, families);
        log::info!("font: {}", family.as_deref().unwrap_or("system monospace"));
        let bold_weight = bold_weight(&font_system, family.as_deref());
        let symbol_family = pick_family(&font_system, &SYMBOL_FONTS.map(String::from));
        let cell_h = (font_px * line_height).round().max(1.0);
        let buffer = Buffer::new(&mut font_system, Metrics::new(font_px, cell_h));
        let mut cache = Self {
            font_system,
            swash: SwashCache::new(),
            buffer,
            bold_weight,
            family,
            symbol_family,
            glyphs: HashMap::new(),
            ascii: [None; ASCII_SLOTS],
            metrics: CellMetrics { width: 1.0, height: cell_h, baseline: 0.0, font_px },
            shelf_x: 0,
            shelf_y: 0,
            shelf_h: 0,
            pending: Vec::new(),
            overflowed: false,
        };
        cache.reset_atlas();
        cache.measure();
        cache
    }

    /// Change font size (e.g. DPI change or zoom) keeping the family.
    pub fn set_size(&mut self, font_px: f32, line_height: f32) {
        let cell_h = (font_px * line_height).round().max(1.0);
        self.buffer.set_metrics(Metrics::new(font_px, cell_h));
        self.metrics.font_px = font_px;
        self.metrics.height = cell_h;
        self.reset_atlas();
        self.measure();
    }

    pub fn set_families(&mut self, families: &[String]) {
        self.family = pick_family(&self.font_system, families);
        self.bold_weight = bold_weight(&self.font_system, self.family.as_deref());
        self.reset_atlas();
        self.measure();
    }

    fn attrs(&self, bold: bool, italic: bool) -> Attrs<'_> {
        let mut a = Attrs::new();
        a.family = match &self.family {
            Some(name) => Family::Name(name),
            None => Family::Monospace,
        };
        if bold {
            a.weight = self.bold_weight;
        }
        if italic {
            a.style = Style::Italic;
        }
        a
    }

    fn shape(&mut self, text: &str, bold: bool, italic: bool) {
        let attrs = self.attrs(bold, italic).clone();
        let attrs_owned = cosmic_text::AttrsOwned::new(&attrs);
        self.buffer.set_size(None, None);
        self.buffer.set_text(text, &attrs_owned.as_attrs(), Shaping::Advanced, None);
        self.buffer.shape_until_scroll(&mut self.font_system, false);
    }

    fn measure(&mut self) {
        self.shape("M", false, false);
        let (mut width, mut baseline) = (self.metrics.font_px * 0.6, self.metrics.font_px);
        if let Some(run) = self.buffer.layout_runs().next() {
            if let Some(g) = run.glyphs.first() {
                width = g.w;
            }
            baseline = run.line_y;
        }
        self.metrics.width = width.round().max(1.0);
        self.metrics.baseline = baseline.round();
    }

    fn reset_atlas(&mut self) {
        self.glyphs.clear();
        self.ascii.fill(None);
        self.pending.clear();
        self.pending.push((0, 0, WHITE, WHITE, vec![255; (WHITE * WHITE * 4) as usize]));
        self.shelf_x = WHITE + GAP;
        self.shelf_y = 0;
        self.shelf_h = WHITE;
    }

    /// UV rect of the solid white patch, for plain rectangles.
    pub fn white_uv() -> [f32; 4] {
        [1.0, 1.0, 2.0, 2.0]
    }

    pub fn get(&mut self, key: GlyphKey) -> Option<Glyph> {
        let slot = key.ascii_slot();
        let known = match slot {
            Some(i) => self.ascii[i],
            None => self.glyphs.get(&key).copied(),
        };
        if let Some(g) = known {
            return g;
        }
        // Rasterizing can clear both when the atlas is full, so store only afterwards.
        let glyph = self.rasterize(key);
        match slot {
            Some(i) => self.ascii[i] = Some(glyph),
            None => {
                self.glyphs.insert(key, glyph);
            }
        }
        glyph
    }

    fn rasterize(&mut self, key: GlyphKey) -> Option<Glyph> {
        if key.c == ' ' || key.c == '\0' {
            return None;
        }
        let (mut physical, mut line_y, mut image) = self.image_for(key)?;
        // Text-style symbols should look like text, not emoji.
        if matches!(image.content, SwashContent::Color) && !is_emoji_presentation(key.c)
            && let Some(symbols) = self.symbol_family.clone()
        {
            let saved = self.family.replace(symbols);
            let mono = self.image_for(key).filter(|(_, _, img)| !matches!(img.content, SwashContent::Color));
            self.family = saved;
            if let Some(found) = mono {
                (physical, line_y, image) = found;
            }
        }
        let (w, h) = (image.placement.width, image.placement.height);
        if w == 0 || h == 0 {
            return None;
        }
        let colored = matches!(image.content, SwashContent::Color);
        let rgba: Vec<u8> = match image.content {
            SwashContent::Mask => image.data.iter().flat_map(|&a| [255, 255, 255, a]).collect(),
            SwashContent::SubpixelMask => image
                .data
                .as_chunks::<4>().0.iter()
                .flat_map(|p| {
                    let a = ((p[0] as u16 + p[1] as u16 + p[2] as u16) / 3) as u8;
                    [255, 255, 255, a]
                })
                .collect(),
            // Premultiply so the shader can treat colored and mask glyphs alike.
            SwashContent::Color => image
                .data
                .as_chunks::<4>().0.iter()
                .flat_map(|p| {
                    let a = p[3] as u16;
                    [(p[0] as u16 * a / 255) as u8, (p[1] as u16 * a / 255) as u8, (p[2] as u16 * a / 255) as u8, p[3]]
                })
                .collect(),
        };
        let (left, top) = (image.placement.left, image.placement.top);

        let (x, y) = self.allocate(w, h)?;
        self.pending.push((x, y, w, h, rgba));

        // Baseline from this shaping run; fallback fonts can have their own.
        let baseline = self.metrics.baseline.max(line_y.round());
        Some(Glyph {
            uv: [x as f32, y as f32, w as f32, h as f32],
            offset: [(physical.x + left) as f32, baseline + physical.y as f32 - top as f32],
            size: [w as f32, h as f32],
            colored,
        })
    }

    fn image_for(&mut self, key: GlyphKey) -> Option<(PhysicalGlyph, f32, SwashImage)> {
        let mut s = [0u8; 4];
        self.shape(key.c.encode_utf8(&mut s), key.bold, key.italic);
        let (physical, line_y) = {
            let run = self.buffer.layout_runs().next()?;
            let g = run.glyphs.first()?;
            (g.physical((0.0, 0.0), 1.0), run.line_y)
        };
        let image = self.swash.get_image(&mut self.font_system, physical.cache_key).clone()?;
        Some((physical, line_y, image))
    }

    fn allocate(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        if w + GAP > ATLAS_SIZE || h + GAP > ATLAS_SIZE {
            return None;
        }
        if self.shelf_x + w + GAP > ATLAS_SIZE {
            self.shelf_y += self.shelf_h + GAP;
            self.shelf_x = 0;
            self.shelf_h = 0;
        }
        if self.shelf_y + h + GAP > ATLAS_SIZE {
            // Full: start over. Glyphs for the current frame get re-rasterized.
            log::debug!("glyph atlas full, clearing");
            self.reset_atlas();
            self.overflowed = true;
            return self.allocate(w, h);
        }
        let pos = (self.shelf_x, self.shelf_y);
        self.shelf_x += w + GAP;
        self.shelf_h = self.shelf_h.max(h);
        Some(pos)
    }
}

/// The heaviest weight between 500 and 800 the family offers, or 700.
fn bold_weight(fs: &FontSystem, family: Option<&str>) -> Weight {
    let Some(family) = family else { return Weight::BOLD };
    fs.db()
        .faces()
        .filter(|f| f.families.iter().any(|(n, _)| n == family))
        .map(|f| f.weight.0)
        .filter(|w| (500..=800).contains(w))
        .min_by_key(|w| w.abs_diff(700))
        .map(Weight)
        .unwrap_or(Weight::BOLD)
}

/// Monochrome fonts with wide symbol coverage, in order of preference.
const SYMBOL_FONTS: [&str; 5] = ["Segoe UI Symbol", "Noto Sans Symbols 2", "Noto Sans Symbols2", "DejaVu Sans", "Symbola"];

/// Characters below the emoji planes that default to emoji presentation (Unicode's
/// Emoji_Presentation=Yes). Everything else there, like ✳ ✻ ➜ ★, is text by default.
fn is_emoji_presentation(c: char) -> bool {
    let u = c as u32;
    u >= 0x1F000
        || matches!(
            c,
            '⌚' | '⌛' | '⏩'..='⏬' | '⏰' | '⏳' | '◽' | '◾' | '☔' | '☕' | '♈'..='♓' | '♿' | '⚓' | '⚡' | '⚪' | '⚫' | '⚽' | '⚾'
                | '⛄' | '⛅' | '⛎' | '⛔' | '⛪' | '⛲' | '⛳' | '⛵' | '⛺' | '⛽' | '✅' | '✊' | '✋' | '✨' | '❌' | '❎'
                | '❓' | '❔' | '❕' | '❗' | '➕' | '➖' | '➗' | '➰' | '➿' | '⬛' | '⬜' | '⭐' | '⭕'
        )
}

fn pick_family(fs: &FontSystem, wanted: &[String]) -> Option<String> {
    for name in wanted {
        let found = fs.db().faces().find_map(|face| {
            face.families.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(n, _)| n.clone())
        });
        if found.is_some() {
            return found;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dingbats_are_text_emoji_are_emoji() {
        for c in ['✳', '✻', '✶', '➜', '★', '⎇', '●'] {
            assert!(!is_emoji_presentation(c), "{c}");
        }
        for c in ['✅', '❌', '⭐', '🚀', '😀'] {
            assert!(is_emoji_presentation(c), "{c}");
        }
    }

    fn ascii_keys() -> impl Iterator<Item = GlyphKey> {
        (0..128u8).flat_map(|c| [(false, false), (true, false), (false, true), (true, true)].map(|(bold, italic)| GlyphKey { c: c as char, bold, italic }))
    }

    fn mono(font_px: f32) -> GlyphCache {
        GlyphCache::new(&["JetBrains Mono".to_string()], font_px, 1.3)
    }

    #[test]
    fn ascii_slots_do_not_collide() {
        let slots: std::collections::HashSet<usize> = ascii_keys().map(|k| k.ascii_slot().unwrap()).collect();
        assert_eq!((slots.len(), slots.iter().max()), (ASCII_SLOTS, Some(&(ASCII_SLOTS - 1))));
        assert_eq!(GlyphKey { c: 'é', bold: false, italic: false }.ascii_slot(), None);
    }

    /// The table answers what rasterizing the character would, every time, and that
    /// includes "nothing to draw".
    #[test]
    fn the_ascii_table_changes_no_answer() {
        let shape = |g: Option<Glyph>| g.map(|g| (g.offset, g.size, g.colored));
        let mut cache = mono(16.0);
        for key in ascii_keys() {
            let first = cache.get(key);
            assert_eq!(cache.get(key), first, "{key:?}");
            assert_eq!(shape(first), shape(cache.rasterize(key)), "{key:?}");
        }
        let plain = |c| GlyphKey { c, bold: false, italic: false };
        assert_eq!(cache.get(plain(' ')), None);
        assert!(cache.get(plain('A')).is_some());
        assert_ne!(cache.get(plain('A')), cache.get(GlyphKey { bold: true, ..plain('A') }));
    }

    /// Changing the size or the font forgets the table: the answers are a fresh cache's.
    #[test]
    fn a_new_size_or_font_clears_the_ascii_table() {
        let keys: Vec<GlyphKey> = ascii_keys().filter(|k| k.c.is_ascii_graphic()).collect();
        let mut cache = mono(16.0);
        let small: Vec<_> = keys.iter().map(|&k| cache.get(k)).collect();
        cache.set_size(24.0, 1.3);
        let mut fresh = mono(24.0);
        let big: Vec<_> = keys.iter().map(|&k| cache.get(k)).collect();
        assert_eq!(big, keys.iter().map(|&k| fresh.get(k)).collect::<Vec<_>>());
        assert_ne!(big, small);
        // Same size, another font (or the same one reloaded): a new atlas either way.
        cache.set_families(&["JetBrains Mono".to_string()]);
        assert!(cache.ascii.iter().all(Option::is_none));
    }

    /// A full atlas starts over mid-frame; a character looked up before that must be
    /// rasterized into the new one, not answered with its place in the old.
    #[test]
    fn a_full_atlas_clears_the_ascii_table() {
        let mut cache = mono(300.0);
        let a = GlyphKey { c: 'A', bold: false, italic: false };
        cache.get(a);
        for key in ascii_keys().filter(|k| k.c.is_ascii_graphic() && *k != a) {
            cache.get(key);
            if cache.overflowed {
                break;
            }
        }
        assert!(cache.overflowed, "the atlas never filled up");
        let uv = cache.get(a).unwrap().uv;
        assert!(cache.pending.iter().any(|&(x, y, w, h, _)| [x as f32, y as f32, w as f32, h as f32] == uv), "'A' is not in the new atlas");
    }

    #[test]
    fn bold_uses_the_same_monospace_family() {
        let mut cache = GlyphCache::new(&["JetBrains Mono".to_string()], 16.0, 1.3);
        let mut faces = Vec::new();
        for bold in [false, true] {
            cache.shape("l", bold, false);
            let run = cache.buffer.layout_runs().next().unwrap();
            let g = &run.glyphs[0];
            let face = cache.font_system.db().face(g.font_id).unwrap();
            faces.push((face.families[0].0.clone(), face.weight.0, g.w));
        }
        assert_eq!(faces[0].0, faces[1].0, "bold fell back to another family");
        assert!(faces[1].1 > faces[0].1, "bold face is not heavier");
        assert_eq!(faces[0].2, faces[1].2, "bold advance differs from regular");
    }
}
