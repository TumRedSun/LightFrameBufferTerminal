// SPDX-License-Identifier: GPL-3.0-only
//! Font rendering via fontdue with a fallback chain (main font + Nerd Font)
//! and a per-glyph raster cache.

use fontdue::{Font, FontSettings};
use std::collections::HashMap;

pub struct Fonts {
    pub fonts: Vec<Font>,
    pub px: f32,
    pub cell_w: usize,
    pub cell_h: usize,
    pub ascent: f32,
    cache: HashMap<(char, usize), Option<CachedGlyph>>,
}

#[derive(Clone)]
pub struct CachedGlyph {
    pub bitmap: Vec<u8>, // coverage 0..=255
    pub w: usize,
    pub h: usize,
    pub xmin: i32,
    pub ymin: i32,
}

impl Fonts {
    pub fn load(paths: &[String], px: f32) -> Option<Fonts> {
        let mut fonts = Vec::new();
        for p in paths {
            match std::fs::read(p) {
                Ok(bytes) => match Font::from_bytes(
                    bytes,
                    FontSettings {
                        collection_index: 0,
                        scale: px,
                        load_substitutions: true,
                    },
                ) {
                    Ok(f) => fonts.push(f),
                    Err(e) => eprintln!("lft: font {p}: {e}"),
                },
                Err(e) => eprintln!("lft: cannot read font {p}: {e}"),
            }
        }
        if fonts.is_empty() {
            // Last-resort embedded fallbacks: try common system fonts.
            for p in [
                "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
                "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
                "/usr/share/fonts/dejavu/DejaVuSansMono.ttf",
            ] {
                if let Ok(bytes) = std::fs::read(p) {
                    if let Ok(f) = Font::from_bytes(
                        bytes,
                        FontSettings {
                            collection_index: 0,
                            scale: px,
                            load_substitutions: true,
                        },
                    ) {
                        fonts.push(f);
                    }
                }
            }
        }
        if fonts.is_empty() {
            eprintln!("lft: no usable font found");
            return None;
        }

        let (ascent, descent, line_gap) = match fonts[0].horizontal_line_metrics(px) {
            Some(lm) => (lm.ascent, lm.descent, lm.line_gap),
            None => {
                let (_, _) = fonts[0].rasterize('M', px);
                (px * 0.8, -(px * 0.25), 0.0)
            }
        };
        let ascent = ascent.max(1.0);
        let descent = descent.abs();
        let cell_h = (ascent + descent + line_gap).ceil().max(1.0) as usize;
        // Use 'M' advance of the primary font.
        let m = fonts[0].rasterize('M', px).0;
        let cell_w = (m.advance_width.max(1.0)).ceil() as usize;

        Some(Fonts {
            fonts,
            px,
            cell_w,
            cell_h,
            ascent,
            cache: HashMap::new(),
        })
    }

    /// Rasterize a cluster's first char, choosing the first font that has it.
    pub fn glyph(&mut self, c: char) -> Option<&CachedGlyph> {
        let idx = self.pick_font(c);
        let px = self.px;
        let key = (c, idx);
        self.cache.entry(key).or_insert_with(|| {
            let f = &self.fonts[idx];
            let (m, bitmap) = f.rasterize(c, px);
            if m.width == 0 || m.height == 0 {
                return None;
            }
            Some(CachedGlyph {
                bitmap,
                w: m.width,
                h: m.height,
                xmin: m.xmin as i32,
                ymin: m.ymin as i32,
            })
        });
        self.cache.get(&key).unwrap().as_ref()
    }

    pub fn pick_font_index(&self, c: char) -> usize {
        self.pick_font(c)
    }

    fn pick_font(&self, c: char) -> usize {
        for (i, f) in self.fonts.iter().enumerate() {
            if f.lookup_glyph_index(c) != 0 {
                return i;
            }
        }
        0
    }
}
