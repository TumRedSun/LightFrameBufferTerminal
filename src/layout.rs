// SPDX-License-Identifier: GPL-3.0-only
//! Pane bookkeeping and master/stack tiling.

use crate::term::Term;
use std::os::unix::io::RawFd;

#[derive(Clone, Copy)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Rect {
    pub fn inset(&self, px: usize) -> Rect {
        Rect {
            x: self.x + px.min(self.w / 2),
            y: self.y + px.min(self.h / 2),
            w: self.w.saturating_sub(px.min(self.w / 2) * 2),
            h: self.h.saturating_sub(px.min(self.h / 2) * 2),
        }
    }
    pub fn cols(&self, cw: usize) -> usize { (self.w / cw.max(1)).max(4) }
    pub fn rows(&self, ch: usize) -> usize { (self.h / ch.max(1)).max(2) }
}

pub struct Pane {
    pub id: u32,
    pub pid: i32,
    pub master: RawFd,
    pub parser: vte::Parser,
    pub term: Term,
    pub opacity: u8,
    pub floating: bool,
    pub dead: bool,
    #[allow(dead_code)]
    pub command: String,
}

pub struct Layout {
    pub panes: Vec<Pane>,
    pub focused: usize,
    pub gap: usize,
    pub master_count: usize,
    pub width: usize,
    pub height: usize,
    pub popup_size: f32,
}

impl Layout {
    pub fn new(width: usize, height: usize, gap: usize, master_count: usize, popup_size: f32) -> Layout {
        Layout { panes: Vec::new(), focused: 0, gap, master_count, width, height, popup_size }
    }

    pub fn tiles(&self) -> Vec<usize> {
        (0..self.panes.len()).filter(|i| !self.panes[*i].floating).collect()
    }

    pub fn focused_idx(&self) -> usize {
        if self.panes.is_empty() { 0 } else { self.focused.min(self.panes.len() - 1) }
    }

    /// Assign rects to tiled panes (master/stack) + popups (centered).
    pub fn compute_rects(&self, cw: usize, ch: usize) -> Vec<Rect> {
        let mut out = vec![Rect { x: 0, y: 0, w: 0, h: 0 }; self.panes.len()];
        let tiles = self.tiles();
        let gap = self.gap;

        if !tiles.is_empty() {
            let n = tiles.len();
            let master = self.master_count.min(n);
            for (slot, idx) in tiles.iter().enumerate() {
                let rect = if slot < master {
                    // master column: left half (or full screen when alone)
                    if n <= master {
                        Rect { x: 0, y: 0, w: self.width, h: self.height }
                    } else {
                        let h = self.height / master as usize;
                        Rect { x: 0, y: slot * h, w: self.width / 2, h }
                    }
                } else {
                    let stack = n - master;
                    let sslot = slot - master;
                    let h = self.height / stack;
                    Rect { x: self.width / 2, y: sslot * h, w: self.width - self.width / 2, h }
                };
                out[*idx] = rect.inset(gap);
            }
        }

        // popups: centered, fraction of screen, last so they sit on top when drawn in order
        for (idx, p) in self.panes.iter().enumerate() {
            if !p.floating {
                continue;
            }
            let frac = self.popup_size.clamp(0.1, 1.0);
            let w = ((self.width as f32 * frac) as usize / cw.max(1)) * cw.max(1);
            let h = ((self.height as f32 * frac) as usize / ch.max(1)) * ch.max(1);
            let x = self.width.saturating_sub(w) / 2;
            let y = self.height.saturating_sub(h) / 2;
            out[idx] = Rect { x, y, w, h };
        }
        out
    }

    pub fn kill_focused(&mut self) {
        if self.panes.is_empty() {
            return;
        }
        let i = self.focused_idx();
        crate::pty::kill_child(self.panes[i].pid);
    }

    pub fn focus(&mut self, dx: i32, dy: i32) {
        let tiles = self.tiles();
        if tiles.is_empty() || !self.panes[self.focused_idx()].floating {
            let n = tiles.len() as i32;
            if n > 1 {
                let cur = tiles.iter().position(|&t| t == self.focused_idx()).unwrap_or(0) as i32;
                let slot = ((cur + dx + dy) % n + n) % n;
                self.focused = tiles[slot as usize];
            }
        }
    }
}
