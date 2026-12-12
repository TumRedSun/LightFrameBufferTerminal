// SPDX-License-Identifier: GPL-3.0-only
//! Window management: panes, monitors, per-monitor workspaces (i3/sway style)
//! and master/stack tiling.
//!
//! Pane terminal state (grid + parser) lives behind a Mutex so each pane has
//! its own reader thread; the compositor locks briefly to snapshot cells.

use crate::term::Term;
use std::os::unix::io::RawFd;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug)]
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
    pub fn cols(&self, cw: usize) -> usize {
        (self.w / cw.max(1)).max(4)
    }
    pub fn rows(&self, ch: usize) -> usize {
        (self.h / ch.max(1)).max(2)
    }
}

/// Terminal state guarded by a mutex, parsed by the main thread.
pub struct TermState {
    pub parser: vte::Parser,
    pub term: Term,
}

pub struct PaneShared {
    /// Raw PTY output chunks queued by the pane's reader thread; the main
    /// thread drains and parses them with a per-frame byte budget so a
    /// flooding child can never starve rendering.
    pub queue: Mutex<std::collections::VecDeque<Vec<u8>>>,
    pub state: Mutex<TermState>,
    pub dirty: AtomicBool,
}

pub struct Pane {
    pub id: u32,
    pub pid: i32,
    pub master: RawFd,
    /// Monitor index this pane lives on.
    pub monitor: usize,
    /// Workspace index (within the monitor) this pane lives on.
    pub workspace: usize,
    pub opacity: u8,
    pub floating: bool,
    pub command: String,
    pub shared: Arc<PaneShared>,
}

impl Pane {
    pub fn mark_dirty(&self) {
        self.shared
            .dirty
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// One workspace: the panes on it + which one has focus.
#[derive(Default, Clone)]
pub struct Ws {
    pub panes: Vec<u32>,
    pub focused: u32,
}

/// Bookkeeping for one physical monitor (its screens/wallpaper live in main).
pub struct MonState {
    pub w: usize,
    pub h: usize,
    pub active_ws: usize,
    pub workspaces: Vec<Ws>,
}

impl MonState {
    pub fn new(w: usize, h: usize, workspaces: usize) -> MonState {
        MonState {
            w,
            h,
            active_ws: 0,
            workspaces: (0..workspaces.max(1)).map(|_| Ws::default()).collect(),
        }
    }
}

pub struct Wm {
    pub panes: Vec<Pane>,
    pub monitors: Vec<MonState>,
    pub active_monitor: usize,
    pub gap: usize,
    pub master_count: usize,
    pub popup_size: f32,
    pub border_width: usize,
    pub next_pane_id: u32,
}

impl Wm {
    pub fn new(
        monitors: Vec<(usize, usize)>,
        workspaces: usize,
        gap: usize,
        master_count: usize,
        popup_size: f32,
        border_width: usize,
    ) -> Wm {
        Wm {
            panes: Vec::new(),
            monitors: monitors
                .iter()
                .map(|&(w, h)| MonState::new(w, h, workspaces))
                .collect(),
            active_monitor: 0,
            gap,
            master_count,
            popup_size,
            border_width,
            next_pane_id: 1,
        }
    }

    pub fn ws(&self, monitor: usize) -> &Ws {
        let m = &self.monitors[monitor];
        &m.workspaces[m.active_ws.min(m.workspaces.len() - 1)]
    }

    pub fn ws_mut(&mut self, monitor: usize) -> &mut Ws {
        let m = self.monitors.get_mut(monitor).unwrap();
        let n = m.workspaces.len();
        &mut m.workspaces[m.active_ws.min(n - 1)]
    }

    /// Indices of panes on (monitor, active workspace).
    pub fn pane_idxs(&self, monitor: usize) -> Vec<usize> {
        let ids: Vec<u32> = self.ws(monitor).panes.clone();
        self.panes
            .iter()
            .enumerate()
            .filter(|(_, p)| ids.contains(&p.id))
            .map(|(i, _)| i)
            .collect()
    }

    pub fn focused_idx(&self) -> Option<usize> {
        let id = self.ws(self.active_monitor).focused;
        if id == 0 {
            return None;
        }
        self.panes.iter().position(|p| p.id == id)
    }

    /// Ensure the focused pane id of `monitor`'s active workspace points at
    /// an existing pane; if not, focus the last one there (or none).
    /// Never steals focus to another monitor.
    pub fn refocus_ws(&mut self, monitor: usize) {
        let ws_i = self.monitors[monitor].active_ws;
        let ids = self.monitors[monitor].workspaces[ws_i].panes.clone();
        let cur = self.monitors[monitor].workspaces[ws_i].focused;
        if !ids.contains(&cur) {
            let newf = ids.last().copied().unwrap_or(0);
            self.monitors[monitor].workspaces[ws_i].focused = newf;
        }
    }

    pub fn set_focused(&mut self, idx: usize) {
        if idx >= self.panes.len() {
            return;
        }
        let p = &self.panes[idx];
        self.active_monitor = p.monitor;
        let ws = &mut self.monitors[p.monitor].workspaces[p.workspace];
        ws.focused = p.id;
    }

    /// Insert a pane onto (monitor, workspace) and focus it.
    pub fn insert_pane(&mut self, pane: Pane) {
        let id = pane.id;
        let (mon, wsp) = (pane.monitor, pane.workspace);
        self.active_monitor = mon;
        let nws = self.monitors[mon].workspaces.len();
        let wsp = wsp.min(nws - 1);
        let ws = &mut self.monitors[mon].workspaces[wsp];
        ws.panes.push(id);
        ws.focused = id;
        self.panes.push(pane);
    }

    /// Remove a pane by index; returns the pane.
    pub fn remove_pane(&mut self, idx: usize) -> Pane {
        let id = self.panes[idx].id;
        for m in &mut self.monitors {
            for w in &mut m.workspaces {
                w.panes.retain(|&x| x != id);
                if w.focused == id {
                    w.focused = w.panes.last().copied().unwrap_or(0);
                }
            }
        }
        self.panes.remove(idx)
    }

    /// Refocus after removals: repair focus of the active monitor only.
    pub fn refocus(&mut self) {
        if self.panes.is_empty() {
            return;
        }
        self.refocus_ws(self.active_monitor);
    }

    pub fn kill_focused(&mut self) {
        if let Some(i) = self.focused_idx() {
            crate::pty::kill_child(self.panes[i].pid);
        }
    }

    /// Cycle focus among tiled panes of the focused monitor/workspace.
    pub fn focus_dir(&mut self, dx: i32, dy: i32) {
        let idxs = self.pane_idxs(self.active_monitor);
        let tiles: Vec<usize> = idxs
            .into_iter()
            .filter(|&i| !self.panes[i].floating)
            .collect();
        if tiles.len() < 2 {
            return;
        }
        let cur_id = self.ws(self.active_monitor).focused;
        let cur = tiles
            .iter()
            .position(|&t| self.panes[t].id == cur_id)
            .unwrap_or(0);
        let n = tiles.len() as i32;
        let slot = ((cur as i32 + dx + dy) % n + n) % n;
        let id = self.panes[tiles[slot as usize]].id;
        self.ws_mut(self.active_monitor).focused = id;
    }

    /// Switch the active workspace of the focused monitor (0-based).
    /// Focus stays on this monitor; if the target workspace has panes,
    /// its last pane gets focus.
    pub fn switch_workspace(&mut self, target: usize) {
        let m = &mut self.monitors[self.active_monitor];
        if target < m.workspaces.len() {
            m.active_ws = target;
        }
        let mon = self.active_monitor;
        self.refocus_ws(mon);
        // focus the restored pane (if any) for key routing
        let id = self.ws(mon).focused;
        if id != 0 {
            if let Some(i) = self.panes.iter().position(|p| p.id == id) {
                let p = &self.panes[i];
                self.active_monitor = p.monitor;
            }
        }
    }

    /// Move the focused pane to another workspace of its monitor.
    pub fn send_to_workspace(&mut self, target: usize) {
        if let Some(i) = self.focused_idx() {
            let (id, mon) = (self.panes[i].id, self.panes[i].monitor);
            let m = &mut self.monitors[mon];
            if target >= m.workspaces.len() || target == m.active_ws {
                return;
            }
            for w in &mut m.workspaces {
                w.panes.retain(|&x| x != id);
            }
            m.workspaces[target].panes.push(id);
            m.workspaces[target].focused = id;
            let mon2 = mon;
            self.refocus_ws(mon2);
        }
    }

    pub fn switch_monitor(&mut self, dir: i32) {
        if self.monitors.len() > 1 {
            let n = self.monitors.len() as i32;
            let cur = self.active_monitor as i32;
            self.active_monitor = (((cur + dir) % n + n) % n) as usize;
            let mon = self.active_monitor;
            self.refocus_ws(mon);
        }
    }

    pub fn goto_monitor(&mut self, target: usize) {
        if target < self.monitors.len() {
            self.active_monitor = target;
            let mon = target;
            self.refocus_ws(mon);
        }
    }

    /// Move the focused pane to another monitor (same workspace index,
    /// clamped); focus follows to the target monitor.
    pub fn send_to_monitor(&mut self, target: usize) {
        if let Some(i) = self.focused_idx() {
            if target >= self.monitors.len() || target == self.panes[i].monitor {
                return;
            }
            let (id, old) = (self.panes[i].id, self.panes[i].monitor);
            let wsp = self.panes[i]
                .workspace
                .min(self.monitors[target].workspaces.len() - 1);
            self.panes[i].monitor = target;
            self.panes[i].workspace = wsp;
            for w in &mut self.monitors[old].workspaces {
                w.panes.retain(|&x| x != id);
                if w.focused == id {
                    w.focused = w.panes.last().copied().unwrap_or(0);
                }
            }
            self.monitors[target].workspaces[wsp].panes.push(id);
            self.monitors[target].workspaces[wsp].focused = id;
            self.active_monitor = target;
        }
    }

    /// Tiling rects for the tiled panes of one monitor+workspace, plus
    /// centered rects for floating popups.  Returns (pane index, rect).
    pub fn compute_rects(&self, monitor: usize, cw: usize, ch: usize) -> Vec<(usize, Rect)> {
        let mut out = Vec::new();
        let mon = &self.monitors[monitor];
        let (mw, mh) = (mon.w, mon.h);
        let idxs = self.pane_idxs(monitor);
        let tiles: Vec<usize> = idxs
            .iter()
            .copied()
            .filter(|&i| !self.panes[i].floating)
            .collect();

        if !tiles.is_empty() {
            let n = tiles.len();
            let master = self.master_count.min(n);
            for (slot, &idx) in tiles.iter().enumerate() {
                let rect = if slot < master {
                    if n <= master {
                        Rect {
                            x: 0,
                            y: 0,
                            w: mw,
                            h: mh,
                        }
                    } else {
                        let h = mh / master;
                        Rect {
                            x: 0,
                            y: slot * h,
                            w: mw / 2,
                            h,
                        }
                    }
                } else {
                    let stack = n - master;
                    let sslot = slot - master;
                    let h = mh / stack;
                    Rect {
                        x: mw / 2,
                        y: sslot * h,
                        w: mw - mw / 2,
                        h,
                    }
                };
                out.push((idx, rect.inset(self.gap)));
            }
        }

        for &idx in &idxs {
            if !self.panes[idx].floating {
                continue;
            }
            let frac = self.popup_size.clamp(0.1, 1.0);
            let w = ((mw as f32 * frac) as usize / cw.max(1)) * cw.max(1);
            let h = ((mh as f32 * frac) as usize / ch.max(1)) * ch.max(1);
            let x = mw.saturating_sub(w) / 2;
            let y = mh.saturating_sub(h) / 2;
            out.push((idx, Rect { x, y, w, h }));
        }
        out
    }
}
