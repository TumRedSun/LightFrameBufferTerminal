// SPDX-License-Identifier: GPL-3.0-only
//! Intermediate frame representation.
//!
//! The compositor builds a `Frame` once per monitor per redraw.  The frame
//! is then rasterised either on the GPU (`gpu.rs`, preferred) or on the CPU
//! (`render.rs`, fallback) — both paths consume the exact same data, which
//! guarantees identical output and makes the GPU path testable.

/// A solid-colour rectangle (cell backgrounds, borders, cursor, popups).
#[derive(Clone, Copy, Debug)]
pub struct SolidQuad {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    /// 0xRRGGBB
    pub color: u32,
    /// 0..=255
    pub alpha: u8,
}

/// A glyph quad.  `slot` indexes into `Frame::atlas`.
#[derive(Clone, Copy, Debug)]
pub struct GlyphQuad {
    /// Top-left pixel position (x may be negative for overhanging glyphs).
    pub x: i16,
    pub y: i16,
    pub w: u16,
    pub h: u16,
    pub slot: u16,
    /// 0xRRGGBB
    pub color: u32,
    /// 0..=255 (already multiplied by pane opacity)
    pub alpha: u8,
    /// Embolden coverage (SGR bold fallback).
    pub bold: bool,
}

/// One glyph's coverage bitmap inside the atlas texture.
#[derive(Clone, Debug)]
pub struct AtlasEntry {
    pub u: u16,
    pub v: u16,
    pub w: u16,
    pub h: u16,
    /// w*h coverage bytes, 0..=255 (alpha only)
    pub coverage: Vec<u8>,
}

/// Persistent glyph atlas: slots are appended, never moved, so GPU texture
/// uploads are incremental and stable across frames.
#[derive(Default)]
pub struct GlyphAtlas {
    pub tex_w: u16,
    pub tex_h: u16,
    pub entries: Vec<AtlasEntry>,
    cursor_x: u16,
    cursor_y: u16,
    row_h: u16,
}

impl GlyphAtlas {
    pub fn new(tex_w: u16, tex_h: u16) -> GlyphAtlas {
        GlyphAtlas {
            tex_w,
            tex_h,
            entries: Vec::new(),
            cursor_x: 0,
            cursor_y: 0,
            row_h: 0,
        }
    }

    /// Append a glyph, return its slot id.  Returns None when the texture
    /// is truly full.  Slots are stable: when the texture is exhausted the
    /// atlas doubles its dimensions (GPU re-uploads everything; the existing
    /// u/v coordinates stay valid).
    pub fn push(&mut self, w: u16, h: u16, coverage: Vec<u8>) -> Option<u16> {
        if w == 0 || h == 0 {
            return None;
        }
        loop {
            let wrap = self.cursor_x + w > self.tex_w;
            if wrap {
                self.cursor_y += self.row_h;
                self.cursor_x = 0;
                self.row_h = 0;
            }
            if self.cursor_y + h <= self.tex_h {
                break;
            }
            // texture exhausted: grow (entries keep their u/v; the cursor has
            // already wrapped past the old bottom and now fits in the taller
            // texture, so packing simply continues)
            if self.tex_w >= 4096 || self.tex_h >= 4096 {
                return None; // hard cap
            }
            self.tex_w = (self.tex_w * 2).min(4096);
            self.tex_h = (self.tex_h * 2).min(4096);
        }
        let slot = self.entries.len() as u16;
        self.entries.push(AtlasEntry {
            u: self.cursor_x,
            v: self.cursor_y,
            w,
            h,
            coverage,
        });
        self.cursor_x += w;
        self.row_h = self.row_h.max(h);
        Some(slot)
    }
}

/// A pre-decoded RGBA image (kitty protocol placement).
#[derive(Clone, Debug)]
pub struct ImageQuad {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    /// Stable cache key (image id + size) for the GPU texture cache.
    pub key: u64,
    /// RGBA8, w*h*4, top-down rows.
    pub rgba: std::sync::Arc<Vec<u8>>,
}

/// Everything needed to rasterise one monitor's frame.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// Wallpaper/background, RGBA8 (GPU texture), width*height*4, top-down.
    pub bg_rgba: std::sync::Arc<Vec<u8>>,
    /// Same wallpaper as XRGB u32s (CPU raster fast path).
    pub bg_xrgb: std::sync::Arc<Vec<u32>>,
    pub solids: Vec<SolidQuad>,
    pub glyphs: Vec<GlyphQuad>,
    pub images: Vec<ImageQuad>,
    /// Shared persistent atlas (not cleared between frames).
    pub atlas: std::sync::Arc<std::sync::Mutex<GlyphAtlas>>,
}
