// SPDX-License-Identifier: GPL-3.0-only
//! Compositing: background image, pane cells, glyphs, kitty images, cursor.

use crate::fb::blend;
use crate::font::Fonts;
use crate::layout::{Layout, Rect};
use crate::term::{ATTR_BOLD, ATTR_ITALIC};
use std::collections::HashMap;
use std::sync::Mutex;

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
        m.insert(id, KittyImg { data, decoded: None });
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

/// Load + cover-scale a background image, or fall back to a solid color.
pub fn build_background(path: &str, color: u32, w: usize, h: usize) -> Vec<u32> {
    let mut buf = vec![color; w * h];
    if path.is_empty() {
        return buf;
    }
    let img = match image::ImageReader::open(path) {
        Ok(r) => match r.decode() {
            Ok(i) => i,
            Err(e) => {
                eprintln!("lft: background {path}: {e}");
                return buf;
            }
        },
        Err(e) => {
            eprintln!("lft: background {path}: {e}");
            return buf;
        }
    };
    let rgba = img.to_rgba8();
    let (iw, ih) = (rgba.width() as usize, rgba.height() as usize);
    if iw == 0 || ih == 0 {
        return buf;
    }
    // cover scale: pick the scale that fills the screen, crop centered
    let scale = (w as f32 / iw as f32).max(h as f32 / ih as f32);
    let (sw, sh) = ((iw as f32 * scale).ceil() as u32, (ih as f32 * scale).ceil() as u32);
    let scaled = image::imageops::resize(&rgba, sw.max(1), sh.max(1), image::imageops::FilterType::Triangle);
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
            buf[y * w + x] = ((p[0] as u32) << 16) | ((p[1] as u32) << 8) | (p[2] as u32);
        }
    }
    buf
}

/// Draw one pane's grid onto the buffer.
#[allow(clippy::too_many_arguments)]
fn draw_pane(
    buf: &mut [u32],
    screen_w: usize,
    rect: Rect,
    pane: &crate::layout::Pane,
    fonts: &mut Fonts,
    focused: bool,
) {
    let (cw, ch) = (fonts.cell_w, fonts.cell_h);
    let fonts_ascent = fonts.ascent;
    let cols = rect.cols(cw).min(pane.term.cols);
    let rows = rect.rows(ch).min(pane.term.rows);
    let opacity = pane.opacity as u32;

    for gy in 0..rows {
        for gx in 0..cols {
            let cell = pane.term.cell(gx, gy);
            let px0 = rect.x + gx * cw;
            let py0 = rect.y + gy * ch;
            // cell background (wide tail shares bg)
            let w = cw.min(screen_w.saturating_sub(px0));
            let h = ch.min(screen_h_of(buf, screen_w).saturating_sub(py0));
            for py in 0..h {
                let row = (py0 + py) * screen_w;
                for px in 0..w {
                    let i = row + px0 + px;
                    buf[i] = blend(buf[i], cell.bg, opacity);
                }
            }
            // glyph
            let c = match cell.text.chars().next() {
                Some(c) if c != ' ' => c,
                _ => continue,
            };
            if let Some(g) = fonts.glyph(c) {
                let bx = px0 as i32 + g.xmin;
                let by = py0 as i32 + fonts_ascent as i32 + g.ymin;
                let (fg, _bg) = if cell.attrs & crate::term::ATTR_REVERSE != 0 { (cell.bg, cell.fg) } else { (cell.fg, cell.bg) };
                for yy in 0..g.h {
                    let dy = by + yy as i32;
                    if dy < 0 || dy >= screen_h_of(buf, screen_w) as i32 {
                        continue;
                    }
                    for xx in 0..g.w {
                        let dx = bx + xx as i32;
                        if dx < 0 || dx >= screen_w as i32 {
                            continue;
                        }
                        let cov = g.bitmap[yy * g.w + xx] as u32;
                        if cov == 0 {
                            continue;
                        }
                        // slight embolden for SGR bold: full coverage
                        let mut alpha = cov;
                        if cell.attrs & ATTR_BOLD != 0 && alpha < 160 {
                            alpha = 160;
                        }
                        let _ = ATTR_ITALIC;
                        let i = (dy as usize) * screen_w + dx as usize;
                        buf[i] = blend(buf[i], fg, alpha.min(255));
                    }
                }
            }
        }
    }

    // kitty image placements
    for pl in &pane.term.images {
        draw_image(buf, screen_w, rect, pl, cols, rows);
    }

    // cursor on focused pane
    if focused && pane.term.cursor_visible && pane.term.cur_y < rows {
        let cx = pane.term.cur_x;
        if cx < cols {
            let px0 = rect.x + cx * cw;
            let py0 = rect.y + pane.term.cur_y * ch;
            let cell = pane.term.cell(cx, pane.term.cur_y);
            let cursor_color = if cell.attrs & crate::term::ATTR_REVERSE != 0 { cell.bg } else { cell.fg };
            for py in 0..ch.min(screen_h_of(buf, screen_w).saturating_sub(py0)) {
                let row = (py0 + py) * screen_w;
                for px in 0..cw.min(screen_w.saturating_sub(px0)) {
                    let i = row + px0 + px;
                    buf[i] = blend(buf[i], cursor_color, 130);
                }
            }
        }
    }
}

fn screen_h_of(_buf: &[u32], screen_w: usize) -> usize {
    // buffer is exactly screen_w * screen_h; we don't know h here cheaply,
    // callers pass rects within bounds, so derive from len.
    _buf.len() / screen_w.max(1)
}

fn draw_image(
    buf: &mut [u32],
    screen_w: usize,
    rect: Rect,
    pl: &crate::term::ImagePlace,
    cols: usize,
    rows: usize,
) {
    let img = decoded(pl.id);
    let Some(img) = img else { return };
    let (cw, ch) = (crate::CELL_W.load(std::sync::atomic::Ordering::Relaxed) as usize,
                    crate::CELL_H.load(std::sync::atomic::Ordering::Relaxed) as usize);
    if cw == 0 || ch == 0 {
        return;
    }
    let ccols = pl.cols.min(cols.saturating_sub(pl.col));
    let crows = pl.rows.min(rows.saturating_sub(pl.row));
    if ccols == 0 || crows == 0 {
        return;
    }
    let tw = (ccols * cw) as u32;
    let th = (crows * ch) as u32;
    let scaled = img.resize_exact(tw.max(1), th.max(1), image::imageops::FilterType::Triangle).to_rgba8();
    let x0 = rect.x + pl.col * cw;
    let y0 = rect.y + pl.row * ch;
    for yy in 0..th as usize {
        let dy = y0 + yy;
        if dy >= screen_h_of(buf, screen_w) {
            break;
        }
        for xx in 0..tw as usize {
            let dx = x0 + xx;
            if dx >= screen_w {
                break;
            }
            let p = scaled.get_pixel(xx as u32, yy as u32);
            let i = dy * screen_w + dx;
            buf[i] = blend(buf[i], ((p[0] as u32) << 16) | ((p[1] as u32) << 8) | (p[2] as u32), p[3] as u32);
        }
    }
}

/// Full frame compose: background + panes (tiles then popups).
pub fn compose(
    buf: &mut [u32],
    screen_w: usize,
    bg: &[u32],
    layout: &Layout,
    fonts: &mut Fonts,
) {
    buf.copy_from_slice(bg);
    let rects = layout.compute_rects(fonts.cell_w, fonts.cell_h);
    let focused = layout.focused_idx();
    for (i, pane) in layout.panes.iter().enumerate() {
        if pane.floating {
            continue;
        }
        draw_pane(buf, screen_w, rects[i], pane, fonts, i == focused);
    }
    for (i, pane) in layout.panes.iter().enumerate() {
        if !pane.floating {
            continue;
        }
        draw_pane(buf, screen_w, rects[i], pane, fonts, i == focused);
    }
}
