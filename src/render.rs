// SPDX-License-Identifier: GPL-3.0-only
//! Frame construction + rasterisation.
//!
//! `build_frame` walks the pane grids and produces a `Frame` (wallpaper,
//! solid quads, glyph quads, kitty images).  The frame is rasterised either
//! on the GPU (`gpu.rs`, preferred) or here on the CPU with rayon (one
//! worker per horizontal band, all cores).

use crate::fb::blend;
use crate::font::Fonts;
use crate::frame::{Frame, GlyphAtlas, GlyphQuad, ImageQuad, SolidQuad};
use crate::layout::{Pane, Rect, Wm};
use crate::term::{ATTR_BOLD, ATTR_REVERSE};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

/// Cached atlas placement per (char, font index).
#[derive(Clone, Copy)]
pub struct GlyphSlotInfo {
    pub slot: u16,
    pub dx: i16,
    pub dy: i16,
    pub w: u16,
    pub h: u16,
}

// ---------------------------------------------------------------------
// Kitty image storage + scaled-RGBA cache
// ---------------------------------------------------------------------

pub struct KittyImg {
    pub data: Vec<u8>,
    decoded: Option<image::DynamicImage>,
}

static IMAGES: Mutex<Option<HashMap<u32, KittyImg>>> = Mutex::new(None);

fn with_images<R>(f: impl FnOnce(&mut HashMap<u32, KittyImg>) -> R) -> R {
    let mut guard = IMAGES.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(HashMap::new))
}

pub fn store_kitty_image(id: u32, data: Vec<u8>) {
    with_images(|m| {
        m.insert(
            id,
            KittyImg {
                data,
                decoded: None,
            },
        );
    });
}

pub fn drop_kitty_image(id: u32) {
    with_images(|m| {
        m.remove(&id);
    });
}

fn decoded(id: u32) -> Option<image::DynamicImage> {
    let mut dec = None;
    with_images(|m| {
        if let Some(img) = m.get_mut(&id) {
            if img.decoded.is_none() {
                img.decoded = image::load_from_memory(&img.data).ok();
            }
            dec = img.decoded.as_ref().map(|d| d.clone());
        }
    });
    dec
}

pub fn kitty_image_size(id: u32) -> Option<(u32, u32)> {
    decoded(id).map(|d| (d.width(), d.height()))
}

/// Cache of already-scaled image placements: key = (id, w, h).
static SCALED: Mutex<Option<HashMap<(u32, u32, u32), Arc<Vec<u8>>>>> = Mutex::new(None);

fn scaled_rgba(id: u32, tw: u32, th: u32) -> Option<Arc<Vec<u8>>> {
    let mut guard = SCALED.lock().unwrap_or_else(|e| e.into_inner());
    let m = guard.get_or_insert_with(HashMap::new);
    if let Some(v) = m.get(&(id, tw, th)) {
        return Some(v.clone());
    }
    let img = decoded(id)?;
    let scaled = img
        .resize_exact(tw.max(1), th.max(1), image::imageops::FilterType::Triangle)
        .to_rgba8();
    let arc = Arc::new(scaled.into_raw());
    m.insert((id, tw, th), arc.clone());
    Some(arc)
}

// ---------------------------------------------------------------------
// Background
// ---------------------------------------------------------------------

/// Load + cover-scale a background image (or solid color).
/// Returns (XRGB buffer for the CPU raster, RGBA bytes for the GPU texture).
pub fn build_background(path: &str, color: u32, w: usize, h: usize) -> (Vec<u32>, Vec<u8>) {
    let mut buf = vec![color; w * h];
    if !path.is_empty() {
        match image::ImageReader::open(path).and_then(|r| {
            r.decode()
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
        }) {
            Ok(img) => {
                let rgba = img.to_rgba8();
                let (iw, ih) = (rgba.width() as usize, rgba.height() as usize);
                if iw > 0 && ih > 0 {
                    let scale = (w as f32 / iw as f32).max(h as f32 / ih as f32);
                    let (sw, sh) = (
                        (iw as f32 * scale).ceil() as u32,
                        (ih as f32 * scale).ceil() as u32,
                    );
                    let scaled = image::imageops::resize(
                        &rgba,
                        sw.max(1),
                        sh.max(1),
                        image::imageops::FilterType::Triangle,
                    );
                    let ox = (sw as usize).saturating_sub(w) / 2;
                    let oy = (sh as usize).saturating_sub(h) / 2;
                    for y in 0..h {
                        let sy = (y + oy) as u32;
                        if sy >= sh {
                            continue;
                        }
                        for x in 0..w {
                            let sx = (x + ox) as u32;
                            if sx >= sw {
                                continue;
                            }
                            let p = scaled.get_pixel(sx, sy);
                            buf[y * w + x] =
                                ((p[0] as u32) << 16) | ((p[1] as u32) << 8) | (p[2] as u32);
                        }
                    }
                }
            }
            Err(e) => eprintln!("lft: background {path}: {e}"),
        }
    }
    let mut rgba = vec![0u8; w * h * 4];
    for (i, p) in buf.iter().enumerate() {
        rgba[i * 4] = (p >> 16) as u8;
        rgba[i * 4 + 1] = (p >> 8) as u8;
        rgba[i * 4 + 2] = *p as u8;
        rgba[i * 4 + 3] = 255;
    }
    (buf, rgba)
}

// ---------------------------------------------------------------------
// Frame builder
// ---------------------------------------------------------------------

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Build the frame for one monitor from the panes visible on it.
/// `items` = (pane index, rect) as returned by `Wm::compute_rects`.
/// `glyph_slots` maps (char, font index) to an atlas slot, deduplicating
/// uploads across frames.
#[allow(clippy::too_many_arguments)]
pub fn build_frame(
    wm: &Wm,
    monitor: usize,
    items: &[(usize, Rect)],
    bg_rgba: Arc<Vec<u8>>,
    bg_xrgb: Arc<Vec<u32>>,
    fonts: &mut Fonts,
    atlas: &Arc<Mutex<GlyphAtlas>>,
    glyph_slots: &mut HashMap<(char, usize), GlyphSlotInfo>,
    border_colors: (u32, u32),
) -> Frame {
    let w = wm.monitors[monitor].w;
    let h = wm.monitors[monitor].h;
    let (cw, ch) = (fonts.cell_w, fonts.cell_h);
    let ascent = fonts.ascent;
    let focused_id = wm.ws(monitor).focused;
    let bw = wm.border_width;
    let mut frame = Frame {
        width: w as u32,
        height: h as u32,
        bg_rgba,
        bg_xrgb,
        solids: Vec::with_capacity(1024),
        glyphs: Vec::with_capacity(4096),
        images: Vec::new(),
        atlas: atlas.clone(),
    };

    for &(pi, rect) in items {
        let pane = &wm.panes[pi];
        let content = if bw > 0 { rect.inset(bw) } else { rect };
        let opacity = pane.opacity as u32;
        let focused = pane.id == focused_id;

        // snapshot the visible grid quickly
        let cols = content.cols(cw).min({
            let st = pane.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.term.cols
        });
        let rows = content.rows(ch).min({
            let st = pane.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.term.rows
        });
        let mut cells: Vec<crate::term::Cell> = Vec::with_capacity(cols * rows);
        {
            let st = pane.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let t = &st.term;
            for gy in 0..rows {
                for gx in 0..cols {
                    cells.push(t.cell(gx, gy).clone());
                }
            }
        }

        // cell backgrounds, merged into horizontal runs
        let mut run_start = 0usize;
        let mut run: Option<(u32)> = None;
        for gy in 0..rows {
            for gx in 0..=cols {
                let bg = if gx < cols {
                    cells[gy * cols + gx].bg
                } else {
                    u32::MAX
                };
                match run {
                    Some(c) if c == bg => {}
                    Some(c) => {
                        push_bg_quad(
                            &mut frame.solids,
                            content,
                            cw,
                            ch,
                            gy,
                            run_start,
                            gx,
                            c,
                            opacity,
                        );
                        run = if gx < cols { Some(bg) } else { None };
                        run_start = gx;
                    }
                    None => {
                        run = Some(bg);
                        run_start = gx;
                    }
                }
            }
        }

        // glyphs
        {
            let mut a = atlas.lock().unwrap_or_else(|e| e.into_inner());
            for gy in 0..rows {
                for gx in 0..cols {
                    let cell = &cells[gy * cols + gx];
                    let c = match cell.text.chars().next() {
                        Some(c) if c != ' ' => c,
                        _ => continue,
                    };
                    // dedup: one atlas entry per (char, font) across all frames
                    let fidx = fonts.pick_font_index(c);
                    let info = match glyph_slots.get(&(c, fidx)) {
                        Some(i) => *i,
                        None => {
                            let Some(g) = fonts.glyph(c) else { continue };
                            if g.w == 0 || g.h == 0 {
                                continue;
                            }
                            let Some(s) = a.push(g.w as u16, g.h as u16, g.bitmap.clone()) else {
                                eprintln!("lft: glyph atlas exhausted");
                                continue;
                            };
                            let info = GlyphSlotInfo {
                                slot: s,
                                dx: g.xmin.max(-8) as i16,
                                dy: ascent as i16 + g.ymin as i16,
                                w: g.w as u16,
                                h: g.h as u16,
                            };
                            glyph_slots.insert((c, fidx), info);
                            info
                        }
                    };
                    let (fg, _) = if cell.attrs & ATTR_REVERSE != 0 {
                        (cell.bg, cell.fg)
                    } else {
                        (cell.fg, cell.bg)
                    };
                    let px = (content.x + gx * cw) as i32 + info.dx as i32;
                    let py = (content.y + gy * ch) as i32 + info.dy as i32;
                    frame.glyphs.push(GlyphQuad {
                        x: px as i16,
                        y: py as i16,
                        w: info.w,
                        h: info.h,
                        slot: info.slot,
                        color: fg,
                        alpha: opacity.min(255) as u8,
                        bold: cell.attrs & ATTR_BOLD != 0,
                    });
                }
            }
        };

        // kitty image placements
        {
            let st = pane.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            for pl in &st.term.images {
                let ccols = pl.cols.min(cols.saturating_sub(pl.col));
                let crows = pl.rows.min(rows.saturating_sub(pl.row));
                if ccols == 0 || crows == 0 || cw == 0 || ch == 0 {
                    continue;
                }
                let tw = (ccols * cw) as u32;
                let th = (crows * ch) as u32;
                if let Some(rgba) = scaled_rgba(pl.id, tw, th) {
                    frame.images.push(ImageQuad {
                        x: (content.x + pl.col * cw) as u16,
                        y: (content.y + pl.row * ch) as u16,
                        w: tw as u16,
                        h: th as u16,
                        key: (pl.id as u64) << 32 | ((tw as u64) << 16) | th as u64,
                        rgba,
                    });
                }
            }
        }

        // cursor on the focused pane
        if focused {
            let st = pane.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let t = &st.term;
            if t.cursor_visible && t.cur_y < rows && t.cur_x < cols {
                let cell = t.cell(t.cur_x, t.cur_y);
                let cc = if cell.attrs & ATTR_REVERSE != 0 {
                    cell.bg
                } else {
                    cell.fg
                };
                frame.solids.push(SolidQuad {
                    x: (content.x + t.cur_x * cw) as u16,
                    y: (content.y + t.cur_y * ch) as u16,
                    w: cw as u16,
                    h: ch as u16,
                    color: cc,
                    alpha: 130,
                });
            }
        }

        // border: drawn around the pane rect; focused = bright accent
        if bw > 0 {
            let color = if focused {
                border_colors.1
            } else {
                border_colors.0
            };
            let (x, y, rw, rh) = (rect.x as u16, rect.y as u16, rect.w as u16, rect.h as u16);
            let b = bw as u16;
            // top, bottom, left, right
            frame.solids.push(SolidQuad {
                x,
                y,
                w: rw,
                h: b,
                color,
                alpha: 255,
            });
            frame.solids.push(SolidQuad {
                x,
                y: y + rh - b,
                w: rw,
                h: b,
                color,
                alpha: 255,
            });
            frame.solids.push(SolidQuad {
                x,
                y: y + b,
                w: b,
                h: rh - 2 * b,
                color,
                alpha: 255,
            });
            frame.solids.push(SolidQuad {
                x: x + rw - b,
                y: y + b,
                w: b,
                h: rh - 2 * b,
                color,
                alpha: 255,
            });
        }
    }
    frame
}

#[allow(clippy::too_many_arguments)]
fn push_bg_quad(
    solids: &mut Vec<SolidQuad>,
    content: Rect,
    cw: usize,
    ch: usize,
    gy: usize,
    x0: usize,
    x1: usize,
    color: u32,
    opacity: u32,
) {
    if x1 <= x0 {
        return;
    }
    solids.push(SolidQuad {
        x: (content.x + x0 * cw) as u16,
        y: (content.y + gy * ch) as u16,
        w: ((x1 - x0) * cw) as u16,
        h: ch as u16,
        color,
        alpha: opacity as u8,
    });
}

// ---------------------------------------------------------------------
// CPU rasteriser (rayon parallel)
// ---------------------------------------------------------------------

/// Blit background, solids, glyphs and images into `out` using all cores.
pub fn raster_cpu(f: &Frame, out: &mut [u32]) {
    let w = f.width as usize;
    let h = f.height as usize;
    debug_assert!(out.len() >= w * h);

    // 1. serial: wallpaper copy (row-wise memcpy from the pre-converted XRGB)
    for row in 0..h {
        out[row * w..(row + 1) * w].copy_from_slice(&f.bg_xrgb[row * w..(row + 1) * w]);
    }

    // 2. parallel bands
    let threads = rayon::current_num_threads().max(1).min(h.max(1));
    let band = (h + threads - 1) / threads;
    let atlas = f.atlas.clone();
    let glyphs = &f.glyphs;
    let solids = &f.solids;
    let images = &f.images;

    out.par_chunks_mut(band * w)
        .enumerate()
        .for_each(|(bi, chunk)| {
            let y0 = bi * band;
            let bh = chunk.len() / w.max(1);
            // solids
            for q in solids {
                let qx = q.x as usize;
                let qy = q.y as usize;
                let (qw, qh) = (q.w as usize, q.h as usize);
                let (yy0, yy1) = (qy.max(y0), (qy + qh).min(y0 + bh));
                if yy0 >= yy1 || qx >= w {
                    continue;
                }
                let xx1 = (qx + qw).min(w);
                for y in yy0..yy1 {
                    let row = (y - y0) * w;
                    for x in qx..xx1 {
                        chunk[row + x] = blend(chunk[row + x], q.color, q.alpha as u32);
                    }
                }
            }
            // glyphs (bold glyphs get a coverage floor so strokes read heavier)
            {
                let a = atlas.lock().unwrap_or_else(|e| e.into_inner());
                for g in glyphs {
                    let (gx, gy) = (g.x as i32, g.y as i32);
                    let (gw, gh) = (g.w as i32, g.h as i32);
                    let (yy0, yy1) = (gy.max(y0 as i32), (gy + gh).min((y0 + bh) as i32));
                    if yy0 >= yy1 || gw == 0 || gh == 0 {
                        continue;
                    }
                    let Some(entry) = a.entries.get(g.slot as usize) else {
                        continue;
                    };
                    let alpha = g.alpha as u32;
                    for yy in yy0..yy1 {
                        let ty = (yy - gy) as usize;
                        if ty >= entry.h as usize {
                            continue;
                        }
                        let dy = (yy as usize - y0) * w;
                        for xx in gx.max(0)..((gx + gw).min(w as i32)) {
                            let tx = (xx - gx) as usize;
                            if tx >= entry.w as usize {
                                continue;
                            }
                            let mut cov = entry.coverage[ty * entry.w as usize + tx] as u32;
                            if cov == 0 {
                                continue;
                            }
                            if g.bold && cov < 160 {
                                cov = 160;
                            }
                            let x = xx as usize;
                            chunk[dy + x] =
                                blend(chunk[dy + x], g.color, (cov * alpha / 255).min(255));
                        }
                    }
                }
            }
            // images
            for img in images {
                let (ix, iy, iw, ih) = (
                    img.x as usize,
                    img.y as usize,
                    img.w as usize,
                    img.h as usize,
                );
                let (yy0, yy1) = (iy.max(y0), (iy + ih).min(y0 + bh));
                if yy0 >= yy1 || ix >= w {
                    continue;
                }
                let xx1 = (ix + iw).min(w);
                for y in yy0..yy1 {
                    let row = (y - y0) * w;
                    let sy = y - iy;
                    for x in ix..xx1 {
                        let si = (sy * iw + (x - ix)) * 4;
                        let a = img.rgba[si + 3] as u32;
                        if a == 0 {
                            continue;
                        }
                        let color = ((img.rgba[si] as u32) << 16)
                            | ((img.rgba[si + 1] as u32) << 8)
                            | (img.rgba[si + 2] as u32);
                        chunk[row + x] = blend(chunk[row + x], color, a);
                    }
                }
            }
        });
}

use rayon::prelude::*;

/// Convenience: `CELL_W`/`CELL_H` globals used by kitty size calculations.
pub fn cell_size() -> (usize, usize) {
    (
        crate::CELL_W.load(Ordering::Relaxed) as usize,
        crate::CELL_H.load(Ordering::Relaxed) as usize,
    )
}

/// FNV hash exposed for GPU bg-change detection.
pub fn bg_hash(bg_rgba: &[u8]) -> u64 {
    fnv1a(bg_rgba)
}
