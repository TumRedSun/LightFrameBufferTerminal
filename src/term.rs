// SPDX-License-Identifier: GPL-3.0-only
//! Terminal grid + VT parser (vte) + kitty graphics protocol subset.

use vte::{Params, Parser};

pub const ATTR_BOLD: u8 = 1;
pub const ATTR_ITALIC: u8 = 2;
pub const ATTR_UNDERLINE: u8 = 4;
pub const ATTR_REVERSE: u8 = 8;

#[derive(Clone)]
pub struct Cell {
    pub text: String, // grapheme cluster (first char is the base glyph)
    pub width: u8,    // 0 = tail of a wide char, 1 or 2
    pub fg: u32,
    pub bg: u32,
    pub attrs: u8,
}

impl Cell {
    pub fn blank(fg: u32, bg: u32) -> Cell {
        Cell { text: " ".into(), width: 1, fg, bg, attrs: 0 }
    }
}

#[derive(Clone)]
pub struct ImagePlace {
    pub id: u32,
    pub col: usize,
    pub row: usize,
    pub cols: usize,
    pub rows: usize,
}

pub struct Term {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<Cell>,
    pub cur_x: usize,
    pub cur_y: usize,
    pub fg: u32,
    pub bg: u32,
    pub attrs: u8,
    pub cursor_visible: bool,
    pub dirty: bool,
    saved_x: usize,
    saved_y: usize,
    saved_fg: u32,
    saved_bg: u32,
    saved_attrs: u8,
    // pending cluster (combining marks arrive as separate print() calls)
    pending: String,
    pending_w: u8,
    // kitty graphics state
    pub images: Vec<ImagePlace>,
    kitty_active: bool,
    kitty_msg: String,
    kitty_partial: Option<Vec<u8>>,
    pub next_img_id: u32,
    pub title: String,
}

fn base_attr_cell(fg: u32, bg: u32) -> Cell {
    Cell::blank(fg, bg)
}

impl Term {
    pub fn new(cols: usize, rows: usize, fg: u32, bg: u32) -> Term {
        let cells = vec![base_attr_cell(fg, bg); cols * rows];
        Term {
            cols,
            rows,
            cells,
            cur_x: 0,
            cur_y: 0,
            fg,
            bg,
            attrs: 0,
            cursor_visible: true,
            dirty: true,
            saved_x: 0,
            saved_y: 0,
            saved_fg: fg,
            saved_bg: bg,
            saved_attrs: 0,
            pending: String::new(),
            pending_w: 0,
            images: Vec::new(),
            kitty_active: false,
            kitty_msg: String::new(),
            kitty_partial: None,
            next_img_id: 1,
            title: String::new(),
        }
    }

    pub fn resize(&mut self, cols: usize, rows: usize, fg: u32, bg: u32) {
        if cols == self.cols && rows == self.rows {
            return;
        }
        let mut new_cells = vec![base_attr_cell(fg, bg); cols * rows];
        for y in 0..self.rows.min(rows) {
            for x in 0..self.cols.min(cols) {
                new_cells[y * cols + x] = self.cells[y * self.cols + x].clone();
            }
        }
        self.cells = new_cells;
        self.cols = cols;
        self.rows = rows;
        self.cur_x = self.cur_x.min(cols.saturating_sub(1));
        self.cur_y = self.cur_y.min(rows.saturating_sub(1));
        self.images.retain(|p| p.col + p.cols <= cols && p.row + p.rows <= rows);
        self.dirty = true;
    }

    pub fn cell(&self, x: usize, y: usize) -> &Cell {
        &self.cells[y * self.cols + x]
    }

    fn put_cell(&mut self, x: usize, y: usize, c: Cell) {
        self.cells[y * self.cols + x] = c;
    }

    fn blank_at(&mut self, x: usize, y: usize) {
        let (fg, bg) = (self.fg, self.bg);
        self.put_cell(x, y, base_attr_cell(fg, bg));
    }

    fn clear_line(&mut self, y: usize, from: usize, to: usize) {
        for x in from..to.min(self.cols) {
            self.blank_at(x, y);
        }
    }

    fn scroll_up(&mut self, n: usize) {
        let (cols, fg, bg) = (self.cols, self.fg, self.bg);
        for _ in 0..n {
            self.cells.drain(0..cols);
            self.cells.extend(vec![base_attr_cell(fg, bg); cols]);
        }
        let mut dropped = Vec::new();
        self.images.retain(|p| {
            if p.row < n {
                dropped.push(p.id);
                false
            } else {
                true
            }
        });
        for p in &mut self.images {
            p.row -= n;
        }
        for id in dropped {
            crate::render::drop_kitty_image(id);
        }
        self.dirty = true;
    }

    fn newline(&mut self) {
        if self.cur_y + 1 >= self.rows {
            self.scroll_up(1);
        } else {
            self.cur_y += 1;
        }
        self.dirty = true;
    }

    fn flush_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.pending);
        let w = self.pending_w;
        self.pending_w = 0;
        if w == 0 {
            return;
        }
        // wrap
        if self.cur_x + w as usize > self.cols {
            self.cur_x = 0;
            self.newline();
        }
        let (fg, bg, attrs) = (self.fg, self.bg, self.attrs);
        let mut cell = Cell { text, width: w, fg, bg, attrs };
        if attrs & ATTR_REVERSE != 0 {
            std::mem::swap(&mut cell.fg, &mut cell.bg);
        }
        self.put_cell(self.cur_x, self.cur_y, cell);
        self.cur_x += w as usize;
        // mark the tail cell of a wide char so it is not drawn as a separate glyph
        if w == 2 && self.cur_x < self.cols {
            let (fg, bg) = (self.fg, self.bg);
            let mut tail = base_attr_cell(fg, bg);
            tail.width = 0;
            self.put_cell(self.cur_x, self.cur_y, tail);
            self.cur_x += 1;
        }
        self.dirty = true;
    }

    pub fn feed(&mut self, parser: &mut Parser, bytes: &[u8]) {
        for &b in bytes {
            parser.advance(self, b);
        }
        self.flush_pending();
    }
}

impl vte::Perform for Term {
    fn print(&mut self, c: char) {
        // attach combining marks to the pending base char
        if !self.pending.is_empty() && unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) == 0 {
            self.pending.push(c);
            return;
        }
        if !self.pending.is_empty() {
            self.flush_pending();
        }
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) as u8;
        if w == 0 {
            return; // stray control-ish char
        }
        self.pending.push(c);
        self.pending_w = w;
    }

    fn execute(&mut self, byte: u8) {
        self.flush_pending();
        match byte {
            b'\x08' => self.cur_x = self.cur_x.saturating_sub(1),
            b'\t' => {
                let next = ((self.cur_x / 8) + 1) * 8;
                self.cur_x = next.min(self.cols.saturating_sub(1));
            }
            b'\n' | b'\x0b' | b'\x0c' => self.newline(),
            b'\r' => self.cur_x = 0,
            b'\x07' => {}
            _ => {}
        }
    }

    fn hook(&mut self, _params: &Params, _intermediates: &[u8], _ignore: bool, action: char) {
        self.flush_pending();
        if action == 'G' {
            self.kitty_active = true;
            self.kitty_msg.clear();
        }
    }

    fn put(&mut self, byte: u8) {
        if self.kitty_active {
            self.kitty_msg.push(byte as char);
        }
    }

    fn unhook(&mut self) {
        if self.kitty_active {
            self.kitty_active = false;
            let msg = std::mem::take(&mut self.kitty_msg);
            self.kitty_dispatch(&msg);
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell: bool) {
        if params.len() >= 2 && params[0] == b"0" || params.len() >= 2 && params[0] == b"2" {
            self.title = String::from_utf8_lossy(params[1]).into_owned();
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        self.flush_pending();
        let p: Vec<u16> = params.iter().flat_map(|s| s.iter()).copied().collect();
        let pr = |i: usize, d: u16| -> u16 {
            if i < p.len() && p[i] != 0 { p[i] } else { d }
        };
        match action {
            'm' => self.sgr(&p),
            'H' | 'f' => {
                let row = pr(0, 1).max(1) as usize - 1;
                let col = pr(1, 1).max(1) as usize - 1;
                self.cur_y = row.min(self.rows - 1);
                self.cur_x = col.min(self.cols - 1);
            }
            'A' => self.cur_y = self.cur_y.saturating_sub(pr(0, 1).max(1) as usize),
            'B' => {
                self.cur_y = (self.cur_y + pr(0, 1).max(1) as usize).min(self.rows - 1)
            }
            'C' => self.cur_x = (self.cur_x + pr(0, 1).max(1) as usize).min(self.cols - 1),
            'D' => self.cur_x = self.cur_x.saturating_sub(pr(0, 1).max(1) as usize),
            'E' => self.cur_x = 0,
            'G' | '`' => self.cur_x = (pr(0, 1).max(1) as usize - 1).min(self.cols - 1),
            'd' => self.cur_y = (pr(0, 1).max(1) as usize - 1).min(self.rows - 1),
            'J' => {
                let mode = pr(0, 0);
                let (fg, bg) = (self.fg, self.bg);
                match mode {
                    0 => {
                        self.clear_line(self.cur_y, self.cur_x, self.cols);
                        for y in self.cur_y + 1..self.rows {
                            for x in 0..self.cols {
                                self.put_cell(x, y, base_attr_cell(fg, bg));
                            }
                        }
                    }
                    1 => {
                        for y in 0..self.cur_y {
                            for x in 0..self.cols {
                                self.put_cell(x, y, base_attr_cell(fg, bg));
                            }
                        }
                        self.clear_line(self.cur_y, 0, self.cur_x + 1);
                    }
                    _ => {
                        self.images.clear();
                        for y in 0..self.rows {
                            for x in 0..self.cols {
                                self.put_cell(x, y, base_attr_cell(fg, bg));
                            }
                        }
                    }
                }
            }
            'K' => {
                let mode = pr(0, 0);
                match mode {
                    0 => self.clear_line(self.cur_y, self.cur_x, self.cols),
                    1 => self.clear_line(self.cur_y, 0, self.cur_x + 1),
                    _ => self.clear_line(self.cur_y, 0, self.cols),
                }
            }
            'X' => {
                let n = pr(0, 1) as usize;
                self.clear_line(self.cur_y, self.cur_x, self.cur_x + n);
            }
            'L' => {
                // insert lines
                let n = pr(0, 1) as usize;
                let (cols, fg, bg) = (self.cols, self.fg, self.bg);
                let y = self.cur_y;
                for _ in 0..n.min(self.rows - y) {
                    for yy in (y..self.rows - 1).rev() {
                        for x in 0..cols {
                            let c = self.cells[yy * cols + x].clone();
                            self.cells[(yy + 1) * cols + x] = c;
                        }
                    }
                    for x in 0..cols {
                        self.put_cell(x, y, base_attr_cell(fg, bg));
                    }
                }
            }
            'M' => {
                // delete lines
                let n = pr(0, 1) as usize;
                let (cols, fg, bg) = (self.cols, self.fg, self.bg);
                let y = self.cur_y;
                for _ in 0..n.min(self.rows - y) {
                    for yy in y..self.rows - 1 {
                        for x in 0..cols {
                            let c = self.cells[(yy + 1) * cols + x].clone();
                            self.cells[yy * cols + x] = c;
                        }
                    }
                    for x in 0..cols {
                        self.put_cell(x, self.rows - 1, base_attr_cell(fg, bg));
                    }
                }
            }
            'h' | 'l' => {
                let private = intermediates.contains(&b'?');
                for sub in params.iter() {
                    for v in sub.iter() {
                        match (*v, action) {
                            (25, 'h') => self.cursor_visible = true,
                            (25, 'l') => self.cursor_visible = false,
                            (1049, 'h') if private => {
                                // alt screen: save cursor, clear
                                self.saved_x = self.cur_x;
                                self.saved_y = self.cur_y;
                                let (fg, bg) = (self.fg, self.bg);
                                for y in 0..self.rows {
                                    for x in 0..self.cols {
                                        self.put_cell(x, y, base_attr_cell(fg, bg));
                                    }
                                }
                            }
                            (1049, 'l') if private => {
                                self.cur_x = self.saved_x;
                                self.cur_y = self.saved_y;
                            }
                            _ => {}
                        }
                    }
                }
            }
            's' => {
                self.saved_x = self.cur_x;
                self.saved_y = self.cur_y;
                self.saved_fg = self.fg;
                self.saved_bg = self.bg;
                self.saved_attrs = self.attrs;
            }
            'u' => {
                self.cur_x = self.saved_x;
                self.cur_y = self.saved_y;
                self.fg = self.saved_fg;
                self.bg = self.saved_bg;
                self.attrs = self.saved_attrs;
            }
            _ => {}
        }
        self.dirty = true;
    }

    fn esc_dispatch(&mut self, _intermediates: &[u8], _ignore: bool, byte: u8) {
        self.flush_pending();
        match byte {
            b'D' => self.newline(),                    // IND
            b'M' => {
                // RI: reverse newline
                if self.cur_y == 0 {
                    self.scroll_up(1);
                } else {
                    self.cur_y -= 1;
                }
            }
            b'E' => {
                self.cur_x = 0;
                self.newline();
            }
            b'7' => {
                self.saved_x = self.cur_x;
                self.saved_y = self.cur_y;
                self.saved_fg = self.fg;
                self.saved_bg = self.bg;
                self.saved_attrs = self.attrs;
            }
            b'8' => {
                self.cur_x = self.saved_x;
                self.cur_y = self.saved_y;
                self.fg = self.saved_fg;
                self.bg = self.saved_bg;
                self.attrs = self.saved_attrs;
            }
            _ => {}
        }
    }
}

impl Term {
    fn sgr(&mut self, p: &[u16]) {
        if p.is_empty() {
            self.attrs = 0;
            self.fg = crate::term::default_fg();
            self.bg = crate::term::default_bg();
            return;
        }
        let mut i = 0;
        while i < p.len() {
            match p[i] {
                0 => {
                    self.attrs = 0;
                    self.fg = crate::term::default_fg();
                    self.bg = crate::term::default_bg();
                }
                1 => self.attrs |= ATTR_BOLD,
                2 => self.attrs &= !ATTR_BOLD,
                3 => self.attrs |= ATTR_ITALIC,
                23 => self.attrs &= !ATTR_ITALIC,
                4 => self.attrs |= ATTR_UNDERLINE,
                24 => self.attrs &= !ATTR_UNDERLINE,
                7 => self.attrs |= ATTR_REVERSE,
                27 => self.attrs &= !ATTR_REVERSE,
                22 => self.attrs &= !ATTR_BOLD,
                30..=37 => self.fg = base_color(p[i] - 30, false),
                39 => self.fg = crate::term::default_fg(),
                40..=47 => self.bg = base_color(p[i] - 40, false),
                49 => self.bg = crate::term::default_bg(),
                90..=97 => self.fg = base_color(p[i] - 90, true),
                100..=107 => self.bg = base_color(p[i] - 100, true),
                38 | 48 => {
                    let is_fg = p[i] == 38;
                    let color = match p.get(i + 1) {
                        Some(2) => {
                            // 38;2;r;g;b (also tolerate 38;2;r;g;b:: style by ignoring extras)
                            if p.len() >= i + 5 {
                                let c = ((p[i + 2].min(255) as u32) << 16)
                                    | ((p[i + 3].min(255) as u32) << 8)
                                    | (p[i + 4].min(255) as u32);
                                i += 5;
                                c
                            } else {
                                i += p.len();
                                0
                            }
                        }
                        Some(5) => {
                            if p.len() >= i + 3 {
                                let c = palette256(p[i + 2]);
                                i += 3;
                                c
                            } else {
                                i += p.len();
                                0
                            }
                        }
                        _ => {
                            i = p.len();
                            0
                        }
                    };
                    if is_fg {
                        self.fg = color;
                    } else {
                        self.bg = color;
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn kitty_dispatch(&mut self, msg: &str) {
        let (head, data_b64) = match msg.split_once(';') {
            Some((h, d)) => (h, d),
            None => (msg, ""),
        };
        let mut action = String::new();
        let mut id: Option<u32> = None;
        let mut m_flag: u32 = 0;
        let mut quiet = false;
        let mut place_rows: usize = 0;
        let mut place_cols: usize = 0;
        let mut dx: usize = 0;
        let mut dy: usize = 0;
        for kv in head.split(',') {
            let (k, v) = match kv.split_once('=') {
                Some(x) => x,
                None => continue,
            };
            match k {
                "a" => action = v.to_string(),
                "i" => id = v.parse().ok(),
                "m" => m_flag = v.parse().unwrap_or(0),
                "q" => quiet = v.parse().unwrap_or(0) != 0,
                "r" => place_rows = v.parse().unwrap_or(0),
                "c" => place_cols = v.parse().unwrap_or(0),
                "x" => dx = v.parse().unwrap_or(0),
                "y" => dy = v.parse().unwrap_or(0),
                _ => {}
            }
        }
        let _ = (quiet, dx, dy);
        match action.as_str() {
            "T" | "t" | "" => {
                // transfer
                use base64::Engine;
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(data_b64.trim_end_matches(['\n', '\r']))
                    .unwrap_or_default();
                let chunk: Vec<u8> = if m_flag == 1 {
                    self.kitty_partial.get_or_insert_with(Vec::new).extend(decoded);
                    Vec::new() // more chunks coming; data stays in kitty_partial
                } else {
                    match self.kitty_partial.take() {
                        Some(mut prev) => {
                            prev.extend(decoded);
                            prev
                        }
                        None => decoded,
                    }
                };
                if m_flag != 1 {
                    let img_id = id.unwrap_or_else(|| {
                        let n = self.next_img_id;
                        self.next_img_id += 1;
                        n
                    });
                    if !chunk.is_empty() {
                        crate::render::store_kitty_image(img_id, chunk);
                    }
                }
            }
            "p" => {
                // display
                if let Some(img_id) = id {
                    let (iw, ih) = crate::render::kitty_image_size(img_id).unwrap_or((0, 0));
                    if iw == 0 {
                        return;
                    }
                    let cw = crate::CELL_W.load(std::sync::atomic::Ordering::Relaxed).max(1) as usize;
                    let ch = crate::CELL_H.load(std::sync::atomic::Ordering::Relaxed).max(1) as usize;
                    let cols = if place_cols > 0 {
                        place_cols
                    } else {
                        ((iw as f32 + cw as f32 - 1.0) / cw as f32).ceil() as usize
                    };
                    let rows = if place_rows > 0 {
                        place_rows
                    } else {
                        ((ih as f32 + ch as f32 - 1.0) / ch as f32).ceil() as usize
                    };
                    let (col, row) = (self.cur_x, self.cur_y);
                    self.images.push(ImagePlace { id: img_id, col, row, cols, rows });
                    // advance cursor
                    self.cur_y = (self.cur_y + rows).min(self.rows - 1);
                    self.dirty = true;
                }
            }
            "d" => {
                if let Some(img_id) = id {
                    self.images.retain(|p| p.id != img_id);
                    crate::render::drop_kitty_image(img_id);
                    self.dirty = true;
                } else {
                    for p in self.images.drain(..) {
                        crate::render::drop_kitty_image(p.id);
                    }
                    self.dirty = true;
                }
            }
            _ => {}
        }
    }
}

pub static DEFAULT_FG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0xE6E6E6);
pub static DEFAULT_BG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x101216);

pub fn default_fg() -> u32 {
    DEFAULT_FG.load(std::sync::atomic::Ordering::Relaxed)
}
pub fn default_bg() -> u32 {
    DEFAULT_BG.load(std::sync::atomic::Ordering::Relaxed)
}

fn base_color(idx: u16, bright: bool) -> u32 {
    const NORMAL: [u32; 8] = [
        0x000000, 0xcd3131, 0x0dbc79, 0xe5e510, 0x2472c8, 0xbc3fbc, 0x11a8cd, 0xe5e5e5,
    ];
    const BRIGHT: [u32; 8] = [
        0x767676, 0xf14c4c, 0x23d18b, 0xf5f543, 0x3b8eea, 0xd670d6, 0x29b8db, 0xffffff,
    ];
    let t = idx as usize & 7;
    if bright { BRIGHT[t] } else { NORMAL[t] }
}

fn palette256(idx: u16) -> u32 {
    if idx < 16 {
        const BASE: [u32; 16] = [
            0x000000, 0xcd3131, 0x0dbc79, 0xe5e510, 0x2472c8, 0xbc3fbc, 0x11a8cd, 0xe5e5e5,
            0x767676, 0xf14c4c, 0x23d18b, 0xf5f543, 0x3b8eea, 0xd670d6, 0x29b8db, 0xffffff,
        ];
        return BASE[idx as usize];
    }
    if idx < 232 {
        let i = idx - 16;
        let r = i / 36;
        let g = (i / 6) % 6;
        let b = i % 6;
        let lev = |v: u16| -> u32 {
            if v == 0 { 0 } else { (v as u32 - 1) * 40 + 95 }
        };
        (lev(r) << 16) | (lev(g) << 8) | lev(b)
    } else {
        let g = ((idx - 232) as u32) * 10 + 8;
        (g << 16) | (g << 8) | g
    }
}
