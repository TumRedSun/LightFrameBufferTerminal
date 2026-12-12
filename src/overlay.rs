// SPDX-License-Identifier: GPL-3.0-only
//! Post-compose screen overlays: portal chooser panel and the interactive
//! screenshot selection UI.
//!
//! Everything here is drawn on the already composited XRGB buffer right
//! before `present()`, so overlays work identically on the GPU and CPU
//! raster paths and never interfere with pane rendering.

use crate::fb::blend;
use crate::font::Fonts;

/// Blend the whole buffer toward white ("the screen slightly whitens"
/// when the interactive screenshot mode is armed).
pub fn whiten(buf: &mut [u32], alpha: u32) {
    for p in buf.iter_mut() {
        *p = blend(*p, 0xffffff, alpha);
    }
}

/// Darken the whole buffer (background dim behind the portal chooser).
pub fn dim(buf: &mut [u32], alpha: u32) {
    for p in buf.iter_mut() {
        *p = blend(*p, 0x000000, alpha);
    }
}

/// (x, y, w, h)
pub type RectPx = (usize, usize, usize, usize);

/// Solid blend fill of a rectangle, clipped to the buffer.
pub fn fill(buf: &mut [u32], w: usize, rect: RectPx, color: u32, alpha: u32) {
    let (x, y, rw, rh) = rect;
    if w == 0 {
        return;
    }
    let h = buf.len() / w;
    let y1 = (y + rh).min(h);
    let x1 = (x + rw).min(w);
    for yy in y..y1 {
        let row = yy * w;
        for xx in x..x1 {
            buf[row + xx] = blend(buf[row + xx], color, alpha);
        }
    }
}

/// Rectangle outline of `t` pixels thickness.
pub fn outline(buf: &mut [u32], w: usize, rect: RectPx, color: u32, t: usize) {
    let (x, y, rw, rh) = rect;
    let t = t.max(1);
    let (rw, rh) = (rw.max(2 * t), rh.max(2 * t));
    fill(buf, w, (x, y, rw, t), color, 255);
    fill(buf, w, (x, y + rh - t, rw, t), color, 255);
    fill(buf, w, (x, y + t, t, rh - 2 * t), color, 255);
    fill(buf, w, (x + rw - t, y + t, t, rh - 2 * t), color, 255);
}

/// Crosshair "cursor" for the screenshot selection: two thin lines.
pub fn crosshair(buf: &mut [u32], w: usize, pos: (usize, usize), color: u32, len: usize) {
    let (x, y) = pos;
    if w == 0 {
        return;
    }
    let (l, t) = (len / 2, 1);
    fill(buf, w, (x.saturating_sub(l), y.saturating_sub(t), len, 2 * t), color, 255);
    fill(buf, w, (x.saturating_sub(t), y.saturating_sub(l), 2 * t, len), color, 255);
}

/// Draw a string with the terminal font (cell-advanced). Coordinates are
/// the top-left of the text's first cell.
pub fn text(buf: &mut [u32], w: usize, x: i32, y: i32, s: &str, color: u32, fonts: &mut Fonts) {
    if w == 0 {
        return;
    }
    let h = buf.len() / w;
    let ascent = fonts.ascent as i32;
    let advance = fonts.cell_w as i32;
    let mut cx = x;
    for c in s.chars() {
        if c != ' ' {
            if let Some(g) = fonts.glyph(c) {
                let (gw, gh) = (g.w, g.h);
                let bm = g.bitmap.clone();
                let gx = cx + g.xmin;
                let gy = y + ascent + g.ymin;
                for yy in 0..gh {
                    let py = gy + yy as i32;
                    if py < 0 || py as usize >= h {
                        continue;
                    }
                    let row = py as usize * w;
                    for xx in 0..gw {
                        let cov = bm[yy * gw + xx] as u32;
                        if cov == 0 {
                            continue;
                        }
                        let px = gx + xx as i32;
                        if px < 0 || px as usize >= w {
                            continue;
                        }
                        let i = row + px as usize;
                        buf[i] = blend(buf[i], color, cov);
                    }
                }
            }
        }
        cx += advance;
    }
}
