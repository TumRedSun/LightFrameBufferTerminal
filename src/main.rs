// SPDX-License-Identifier: GPL-3.0-only
//! lft — lightweight framebuffer terminal.
//! No X11/Wayland: DRM/KMS multi-monitor (preferred) or /dev/fb0, evdev
//! keyboards, vte grids, fontdue rendering, kitty graphics, master/stack
//! tiling, per-monitor workspaces, popups.
//!
//! Threading: one reader thread per PTY feeds its pane's grid; the main
//! thread runs the event loop + composition; rasterisation is GPU-first
//! (EGL/GLES2 or GLX, runtime-loaded) with a rayon-parallel CPU fallback
//! that uses every core.

mod clip;
mod config;
mod fb;
mod font;
mod frame;
mod gpu;
mod input;
mod layout;
mod overlay;
mod portal;
mod pty;
mod render;
mod screen;
mod screen_drm;
mod stream;
mod term;

use frame::GlyphAtlas;
use layout::{Pane, PaneShared, Rect, TermState, Wm};
use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Token};
use screen::Screen;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

pub static CELL_W: AtomicU32 = AtomicU32::new(8);
pub static CELL_H: AtomicU32 = AtomicU32::new(16);

const TOKEN_KB: usize = 1;
const TOKEN_WAKE: usize = 2;

static START_T: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

enum PaneEvent {
    Dead(i32),
}

struct Monitor {
    screen: Box<dyn Screen>,
    gpu: Option<gpu::GpuRenderer>,
    bg_xrgb: Arc<Vec<u32>>,
    bg_rgba: Arc<Vec<u8>>,
    buf: Vec<u32>,
}

struct Perf {
    frames: u64,
    total_us: u128,
    max_us: u128,
    compose_ms: Vec<f64>,
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

struct Args {
    config: Option<String>,
    shot: Option<String>,
    monitors: usize,
    test_ms: u64,
    spawns: Vec<String>,
    events: Vec<(u64, CliEvent)>,
    perf: bool,
}

#[derive(Clone)]
enum CliEvent {
    Key(String),
    Send(String),
    Kitty(String),
    Snap(String),
}

fn parse_args() -> Args {
    let a: Vec<String> = std::env::args().collect();
    let mut args = Args {
        config: None,
        shot: None,
        monitors: 2,
        test_ms: 8000,
        spawns: Vec::new(),
        events: Vec::new(),
        perf: std::env::var("LFT_PERF").is_ok(),
    };
    let mut i = 1;
    while i < a.len() {
        match a[i].as_str() {
            "--config" if i + 1 < a.len() => {
                args.config = Some(a[i + 1].clone());
                i += 1;
            }
            "--shot" if i + 1 < a.len() => {
                args.shot = Some(a[i + 1].clone());
                i += 1;
            }
            "--monitors" if i + 1 < a.len() => {
                args.monitors = a[i + 1].parse().unwrap_or(2);
                i += 1;
            }
            "--test-ms" if i + 1 < a.len() => {
                args.test_ms = a[i + 1].parse().unwrap_or(8000);
                i += 1;
            }
            "--spawn" if i + 1 < a.len() => {
                args.spawns.push(a[i + 1].clone());
                i += 1;
            }
            "--snap-after" if i + 1 < a.len() => {
                let v = &a[i + 1];
                if let Some((ms, prefix)) = v.split_once(':') {
                    args.events
                        .push((ms.parse().unwrap_or(0), CliEvent::Snap(prefix.into())));
                }
                i += 1;
            }
            "--perf" => args.perf = true,
            "--key-after" if i + 1 < a.len() => {
                // MS:KEY
                let v = &a[i + 1];
                if let Some((ms, key)) = v.split_once(':') {
                    args.events
                        .push((ms.parse().unwrap_or(0), CliEvent::Key(key.into())));
                }
                i += 1;
            }
            "--send-after" if i + 1 < a.len() => {
                let v = &a[i + 1];
                if let Some((ms, text)) = v.split_once(':') {
                    args.events
                        .push((ms.parse().unwrap_or(0), CliEvent::Send(text.into())));
                }
                i += 1;
            }
            "--kitty-image" if i + 1 < a.len() => {
                // MS:PATH (ms optional -> default 1500)
                let v = &a[i + 1];
                if let Some((ms, path)) = v.split_once(':') {
                    if let Ok(ms) = ms.parse::<u64>() {
                        args.events.push((ms, CliEvent::Kitty(path.into())));
                    } else {
                        args.events.push((1500, CliEvent::Kitty(v.clone())));
                    }
                } else {
                    args.events.push((1500, CliEvent::Kitty(v.clone())));
                }
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    args
}

// ---------------------------------------------------------------------------
// Pane reader threads
// ---------------------------------------------------------------------------

fn wake(wake_fd: RawFd) {
    let one: u64 = 1;
    unsafe {
        libc::write(wake_fd, &one as *const u64 as *const libc::c_void, 8);
    }
}

fn spawn_reader(
    master: RawFd,
    pid: i32,
    shared: Arc<PaneShared>,
    wake_fd: RawFd,
    tx: mpsc::Sender<PaneEvent>,
) {
    std::thread::Builder::new()
        .name(format!("pty-{pid}"))
        .spawn(move || {
            let debug = std::env::var("LFT_DEBUG").is_ok();
            if debug {
                eprintln!("lft: reader {pid} started (fd {master})");
            }
            let mut buf = vec![0u8; 65536];
            loop {
                let n =
                    unsafe { libc::read(master, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                if debug {
                    eprintln!("lft: reader {pid} read {n} bytes");
                }
                if n > 0 {
                    // queue the raw chunk; parsing happens on the main thread
                    // with a bounded per-frame budget (keeps critical sections
                    // tiny so rendering can never starve)
                    let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                    q.push_back(buf[..n as usize].to_vec());
                    drop(q);
                    shared.dirty.store(true, Ordering::Relaxed);
                    continue;
                }
                if n < 0 {
                    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if err == libc::EINTR {
                        continue;
                    }
                    if err == libc::EAGAIN {
                        // fd should be blocking; be safe anyway
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    break;
                }
                break; // EOF: child closed its side
            }
            let _ = tx.send(PaneEvent::Dead(pid));
            wake(wake_fd);
            unsafe {
                libc::close(master);
            }
        })
        .ok();
}

fn spawn_pane(
    wm: &mut Wm,
    cfg: &config::Config,
    command: &str,
    shell: &str,
    is_shell: bool,
    floating: bool,
    monitor: Option<usize>,
    wake_fd: RawFd,
    tx: &mpsc::Sender<PaneEvent>,
    cols: usize,
    rows: usize,
) -> bool {
    let (master, pid) = match pty::spawn_pty(cols as u16, rows as u16, command, shell, is_shell) {
        Some(x) => x,
        None => return false,
    };

    // window rules: match on command basename
    let basename = command
        .split_whitespace()
        .next()
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string();
    let mut rule_monitor: Option<usize> = None;
    let mut opacity: u8 = if cfg.opacity == 0 { 255 } else { cfg.opacity };
    let mut rule_floating = floating;
    for r in &cfg.rules {
        if !r.r#match.is_empty() && basename.contains(&r.r#match) {
            rule_monitor = Some(r.monitor as usize);
            if let Some(o) = r.opacity {
                opacity = o;
            }
            if r.floating {
                rule_floating = true;
            }
            break;
        }
    }

    let mon = match rule_monitor {
        Some(m) if m < wm.monitors.len() => m,
        _ => wm.active_monitor,
    };
    let wsp = wm.monitors[mon].active_ws;

    let shared = Arc::new(PaneShared {
        queue: Mutex::new(std::collections::VecDeque::new()),
        state: Mutex::new(TermState {
            parser: vte::Parser::new(),
            term: term::Term::new(cols, rows, term::default_fg(), term::default_bg()),
        }),
        dirty: AtomicBool::new(true),
    });

    let pane = Pane {
        id: wm.next_pane_id,
        pid,
        master,
        monitor: mon,
        workspace: wsp,
        opacity,
        floating: rule_floating,
        command: command.to_string(),
        shared: shared.clone(),
    };
    wm.next_pane_id += 1;
    wm.insert_pane(pane);
    spawn_reader(master, pid, shared, wake_fd, tx.clone());
    true
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

enum Outcome {
    Handled,
    Quit,
}

// ---------------------------------------------------------------------------
// UI modes: normal tiling, portal chooser popup, interactive shot selection
// ---------------------------------------------------------------------------

enum UiMode {
    Normal,
    /// Portal request awaiting a source pick (monitors / visible windows).
    Chooser(Chooser),
    /// Interactive screenshot: frozen frame, space = point 1, arrows =
    /// cursor, enter = grab the region into the clipboard.
    ShotSel(ShotSel),
}

struct Chooser {
    title: String,
    kind: portal::ReqKind,
    entries: Vec<ChooserEntry>,
    sel: usize,
    client: UnixStream,
}

enum ChooserEntry {
    Monitor(usize),
    /// Pane index into `Wm::panes`.
    Window(usize),
}

impl Clone for ChooserEntry {
    fn clone(&self) -> Self {
        *self
    }
}

impl Copy for ChooserEntry {}

struct ShotSel {
    /// Frozen composited buffer of every monitor at activation time.
    frozen: Vec<Vec<u32>>,
    monitor: usize,
    mw: usize,
    mh: usize,
    cur: (usize, usize),
    pt1: Option<(usize, usize)>,
}

fn exec_action(
    action: &str,
    command: &str,
    wm: &mut Wm,
    cfg: &config::Config,
    shell: &str,
    wake_fd: RawFd,
    tx: &mpsc::Sender<PaneEvent>,
    layout_dirty: &mut bool,
    monitors: &[Monitor],
    streamer: &mut Option<stream::Streamer>,
) -> Outcome {
    let n_mon = wm.monitors.len();
    if std::env::var("LFT_DEBUG").is_ok() {
        eprintln!(
            "lft-debug: action={action} cmd={command} active_mon={} at {} ms",
            wm.active_monitor,
            START_T.get().map(|t| t.elapsed().as_millis()).unwrap_or(0)
        );
    }
    match action {
        "quit" => return Outcome::Quit,
        "kill" => wm.kill_focused(),
        "focus_left" | "focus_prev" => wm.focus_dir(-1, 0),
        "focus_right" | "focus_next" => wm.focus_dir(1, 0),
        "focus_up" => wm.focus_dir(0, -1),
        "focus_down" => wm.focus_dir(0, 1),
        "spawn" => {
            let cmd = if command.is_empty() { shell } else { command };
            let is_shell = command.is_empty();
            let (cw, ch) = cell_dims(wm);
            let (mcols, mrows) = {
                let m = &wm.monitors[wm.active_monitor];
                (m.w / cw.max(1), m.h / ch.max(1))
            };
            spawn_pane(
                wm,
                cfg,
                cmd,
                shell,
                is_shell,
                false,
                None,
                wake_fd,
                tx,
                (mcols / 2).max(20),
                (mrows / 2).max(10),
            );
            *layout_dirty = true;
        }
        "popup" => {
            let cmd = if command.is_empty() { shell } else { command };
            let is_shell = command.is_empty();
            let (cw, ch) = cell_dims(wm);
            let (mcols, mrows) = {
                let m = &wm.monitors[wm.active_monitor];
                (m.w / cw.max(1), m.h / ch.max(1))
            };
            let frac = wm.popup_size.clamp(0.1, 1.0);
            spawn_pane(
                wm,
                cfg,
                cmd,
                shell,
                is_shell,
                true,
                None,
                wake_fd,
                tx,
                ((mcols as f32 * frac) as usize).max(20),
                ((mrows as f32 * frac) as usize).max(10),
            );
            *layout_dirty = true;
        }
        "toggle_transparency" => {
            if let Some(i) = wm.focused_idx() {
                let def = if cfg.opacity == 0 { 255 } else { cfg.opacity };
                wm.panes[i].opacity = if wm.panes[i].opacity == 255 { def } else { 255 };
                wm.panes[i].mark_dirty();
            }
        }
        "focus_monitor" => match command {
            "next" => wm.switch_monitor(1),
            "prev" => wm.switch_monitor(-1),
            _ => {
                if let Ok(n) = command.parse::<usize>() {
                    wm.goto_monitor(n.saturating_sub(1));
                }
            }
        },
        "send_to_monitor" => match command {
            "next" => {
                let t = (wm.active_monitor + 1) % n_mon;
                wm.send_to_monitor(t);
            }
            "prev" => {
                let t = (wm.active_monitor + n_mon - 1) % n_mon;
                wm.send_to_monitor(t);
            }
            _ => {
                if let Ok(n) = command.parse::<usize>() {
                    wm.send_to_monitor(n.saturating_sub(1));
                }
            }
        },
        "focus_workspace" => {
            if let Ok(n) = command.parse::<usize>() {
                wm.switch_workspace(n.saturating_sub(1));
            }
            *layout_dirty = true;
        }
        "send_to_workspace" => {
            if let Ok(n) = command.parse::<usize>() {
                wm.send_to_workspace(n.saturating_sub(1));
            }
            *layout_dirty = true;
        }
        "screenshot" => {
            let dir = expand_tilde(if cfg.screenshot_dir.is_empty() {
                "~/Pictures"
            } else {
                &cfg.screenshot_dir
            });
            let _ = std::fs::create_dir_all(&dir);
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            for (i, m) in monitors.iter().enumerate() {
                let path = format!("{}/lft-{}-m{}.png", dir, ts, i + 1);
                match save_monitor_png(m, &path) {
                    Ok(_) => eprintln!("lft: screenshot {}", path),
                    Err(e) => eprintln!("lft: screenshot {}: {e}", path),
                }
            }
        }
        "toggle_stream" => {
            if let Some(s) = streamer.take() {
                s.stop();
                eprintln!("lft: stream off");
            } else {
                let sc = cfg.stream.clone().unwrap_or_default();
                if sc.port == 0 {
                    eprintln!("lft: stream: [stream] port is 0, set it in the config");
                } else {
                    let dims: Vec<(usize, usize)> = monitors
                        .iter()
                        .map(|m| (m.screen.width(), m.screen.height()))
                        .collect();
                    if let Some(s) = stream::Streamer::start(&sc, &dims) {
                        *streamer = Some(s);
                    }
                }
            }
        }
        other => eprintln!("lft: unknown action: {other}"),
    }
    Outcome::Handled
}

fn cell_dims(wm: &Wm) -> (usize, usize) {
    (
        CELL_W.load(Ordering::Relaxed) as usize,
        CELL_H.load(Ordering::Relaxed) as usize,
    )
}

// ---------------------------------------------------------------------------
// Key routing through UI modes
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn process_key(
    raw: &input::RawKey,
    mode: &mut UiMode,
    wm: &mut Wm,
    cfg: &config::Config,
    monitors: &mut [Monitor],
    fonts: &mut font::Fonts,
    portal: &Option<portal::Portal>,
    binds: &[config::Bind],
    bind_table: &input::BindTable,
    layout_dirty: &mut bool,
    streamer: &mut Option<stream::Streamer>,
    event_tx: &mpsc::Sender<PaneEvent>,
    wake_fd: RawFd,
    shell: &str,
) -> Outcome {
    match mode {
        UiMode::Chooser(_) => {
            let ch = std::mem::replace(mode, UiMode::Normal);
            if let UiMode::Chooser(ch) = ch {
                *mode = chooser_key(ch, raw, wm, monitors, fonts, portal);
            }
            Outcome::Handled
        }
        UiMode::ShotSel(_) => {
            let sel = match std::mem::replace(mode, UiMode::Normal) {
                UiMode::ShotSel(sel) => sel,
                _ => return Outcome::Handled,
            };
            let mut sel = sel;
            if shotsel_key(&mut sel, raw, cfg) {
                *mode = UiMode::Normal;
            } else {
                *mode = UiMode::ShotSel(sel);
            }
            Outcome::Handled
        }
        UiMode::Normal => {
            if let Some(bi) = bind_table.match_key(raw) {
                let b = binds[bi].clone();
                match b.action.as_str() {
                    "screenshot_region" => {
                        *mode = UiMode::ShotSel(enter_shot_sel(wm, monitors));
                        Outcome::Handled
                    }
                    "paste" => {
                        paste_clipboard(wm, cfg, fonts);
                        Outcome::Handled
                    }
                    _ => exec_action(
                        &b.action,
                        &b.command,
                        wm,
                        cfg,
                        shell,
                        wake_fd,
                        event_tx,
                        layout_dirty,
                        monitors,
                        streamer,
                    ),
                }
            } else if let Some(bytes) = input::to_pty_bytes(raw) {
                pty_send(wm, &bytes);
                Outcome::Handled
            } else {
                Outcome::Handled
            }
        }
    }
}

fn chooser_key(
    mut ch: Chooser,
    raw: &input::RawKey,
    wm: &mut Wm,
    monitors: &[Monitor],
    _fonts: &mut font::Fonts,
    portal: &Option<portal::Portal>,
) -> UiMode {
    let code = raw.code;
    let k = |name: &str| input::keyname_to_code(name).unwrap_or(0);
    if code == k("up") {
        ch.sel = ch.sel.saturating_sub(1);
        return UiMode::Chooser(ch);
    }
    if code == k("down") {
        if ch.sel + 1 < ch.entries.len() {
            ch.sel += 1;
        }
        return UiMode::Chooser(ch);
    }
    if code == k("esc") {
        if let Some(p) = portal {
            p.answer_cancel(ch.client);
        }
        return UiMode::Normal;
    }
    if (code == k("enter") || code == k("kpenter")) && !ch.entries.is_empty() {
        if let Some(p) = portal {
            resolve_chooser(ch, wm, monitors, p);
        }
        return UiMode::Normal;
    }
    UiMode::Chooser(ch) // everything else is swallowed while choosing
}

fn resolve_chooser(
    ch: Chooser,
    wm: &mut Wm,
    monitors: &[Monitor],
    portal: &portal::Portal,
) {
    let Some(entry) = ch.entries.get(ch.sel).copied() else {
        portal.answer_cancel(ch.client);
        return;
    };
    match ch.kind {
        portal::ReqKind::Screenshot => {
            let (w, h, rgb) = match entry {
                ChooserEntry::Monitor(mi) => {
                    let mi = mi.min(monitors.len().saturating_sub(1));
                    let m = &monitors[mi];
                    let rect = Rect { x: 0, y: 0, w: m.screen.width(), h: m.screen.height() };
                    region_rgb(&m.buf, m.screen.width(), rect)
                }
                ChooserEntry::Window(pi) => match pane_rect(wm, pi) {
                    Some((mi, rect)) => {
                        let m = &monitors[mi];
                        region_rgb(&m.buf, m.screen.width(), rect)
                    }
                    None => {
                        portal.answer_cancel(ch.client);
                        return;
                    }
                },
            };
            portal.answer_screenshot(ch.client, &rgb, w, h);
        }
        portal::ReqKind::Stream => {
            let (source, dims) = match entry {
                ChooserEntry::Monitor(mi) => {
                    let mi = mi.min(monitors.len().saturating_sub(1));
                    (
                        portal::Source::Monitor(mi),
                        (monitors[mi].screen.width(), monitors[mi].screen.height()),
                    )
                }
                ChooserEntry::Window(pi) => match pane_rect(wm, pi) {
                    Some((_, rect)) => (
                        portal::Source::Pane(wm.panes[pi].id),
                        (rect.w, rect.h),
                    ),
                    None => {
                        portal.answer_cancel(ch.client);
                        return;
                    }
                },
            };
            portal.start_stream(ch.client, source, dims);
        }
    }
}

/// Current rect of a visible pane: (monitor index, rect).
fn pane_rect(wm: &Wm, pane_idx: usize) -> Option<(usize, Rect)> {
    let pane = wm.panes.get(pane_idx)?;
    let (cw, ch) = cell_dims(wm);
    wm.compute_rects(pane.monitor, cw, ch)
        .iter()
        .find(|(i, _)| *i == pane_idx)
        .map(|(_, r)| (pane.monitor, *r))
}

fn shotsel_key(sel: &mut ShotSel, raw: &input::RawKey, cfg: &config::Config) -> bool {
    let code = raw.code;
    let k = |name: &str| input::keyname_to_code(name).unwrap_or(0);
    let step = if raw.mods.shift { 1 } else { 8 };
    let mx = sel.mw.saturating_sub(1);
    let my = sel.mh.saturating_sub(1);
    if code == k("up") {
        sel.cur.1 = sel.cur.1.saturating_sub(step).min(my);
    } else if code == k("down") {
        sel.cur.1 = (sel.cur.1 + step).min(my);
    } else if code == k("left") {
        sel.cur.0 = sel.cur.0.saturating_sub(step).min(mx);
    } else if code == k("right") {
        sel.cur.0 = (sel.cur.0 + step).min(mx);
    } else if code == k("space") {
        sel.pt1 = Some(sel.cur);
    } else if code == k("enter") || code == k("kpenter") {
        let Some(p1) = sel.pt1 else { return false }; // point 1 not set yet
        let rect = norm_rect(p1, sel.cur);
        let (_, _, rgb) = region_rgb(&sel.frozen[sel.monitor], sel.mw, rect);
        let png = portal::encode_png(&rgb, rect.w as u32, rect.h as u32);
        clip::set_image(png.clone());
        let dir = expand_tilde(if cfg.screenshot_dir.is_empty() {
            "~/Pictures"
        } else {
            &cfg.screenshot_dir
        });
        let _ = std::fs::create_dir_all(&dir);
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let path = format!("{dir}/lft-shot-{ts}.png");
        match std::fs::write(&path, &png) {
            Ok(_) => eprintln!("lft: shot {}x{} -> clipboard + {path}", rect.w, rect.h),
            Err(e) => eprintln!("lft: shot -> clipboard ({path}: {e})"),
        }
        return true;
    } else if code == k("esc") {
        eprintln!("lft: shot cancelled");
        return true;
    }
    // everything else is swallowed while selecting
    false
}

fn norm_rect(a: (usize, usize), b: (usize, usize)) -> Rect {
    Rect {
        x: a.0.min(b.0),
        y: a.1.min(b.1),
        w: a.0.abs_diff(b.0) + 1,
        h: a.1.abs_diff(b.1) + 1,
    }
}

/// Grab a rect out of an xrgb buffer as RGB8.
fn region_rgb(buf: &[u32], buf_w: usize, rect: Rect) -> (usize, usize, Vec<u8>) {
    let mut rgb = Vec::with_capacity(rect.w * rect.h * 3);
    for y in rect.y..rect.y + rect.h {
        let row = y * buf_w;
        for x in rect.x..rect.x + rect.w {
            let p = buf[row + x];
            rgb.push(((p >> 16) & 0xff) as u8);
            rgb.push(((p >> 8) & 0xff) as u8);
            rgb.push((p & 0xff) as u8);
        }
    }
    (rect.w, rect.h, rgb)
}

fn enter_shot_sel(wm: &Wm, monitors: &[Monitor]) -> ShotSel {
    let mi = wm.active_monitor.min(monitors.len().saturating_sub(1));
    let (mw, mh) = (monitors[mi].screen.width(), monitors[mi].screen.height());
    ShotSel {
        frozen: monitors.iter().map(|m| m.buf.clone()).collect(),
        monitor: mi,
        mw,
        mh,
        cur: (mw / 2, mh / 2),
        pt1: None,
    }
}

fn paste_clipboard(wm: &mut Wm, cfg: &config::Config, fonts: &mut font::Fonts) {
    match clip::get() {
        clip::Clip::Empty => eprintln!("lft: paste: clipboard is empty"),
        clip::Clip::Text(t) => pty_send(wm, t.as_bytes()),
        clip::Clip::Files(v) => {
            let s = v
                .iter()
                .map(|p| shell_quote(p))
                .collect::<Vec<_>>()
                .join(" ");
            pty_send(wm, s.as_bytes());
        }
        clip::Clip::Image(png) => {
            // save it so the shell can reference the file, then display it
            // inline in the terminal via the kitty graphics protocol
            let dir = expand_tilde(if cfg.screenshot_dir.is_empty() {
                "~/Pictures"
            } else {
                &cfg.screenshot_dir
            });
            let _ = std::fs::create_dir_all(&dir);
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let path = format!("{dir}/lft-pasted-{ts}.png");
            if let Err(e) = std::fs::write(&path, &png) {
                eprintln!("lft: paste: {path}: {e}");
                return;
            }
            let Some(fi) = wm.focused_idx() else { return };
            let dims = image::load_from_memory(&png)
                .map(|i| (i.width() as usize, i.height() as usize))
                .unwrap_or((100, 100));
            let (cw, chh) = (fonts.cell_w.max(1), fonts.cell_h.max(1));
            let mon = &wm.monitors[wm.panes[fi].monitor];
            let max_w_cells = (((mon.w as f32) * 0.6) as usize / cw).clamp(4, 60);
            let cells_w = (dims.0 / cw).clamp(2, max_w_cells);
            let cells_h =
                ((cells_w * cw * dims.1 / dims.0.max(1)) / chh).clamp(2, 40);
            let bytes = build_kitty_bytes(&path, cw, chh, cells_w as u32, cells_h as u32);
            let pane = &mut wm.panes[fi];
            {
                let mut st = pane.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let TermState { parser, term } = &mut *st;
                term.feed(parser, &bytes);
            }
            pane.mark_dirty();
            pty_send(wm, path.as_bytes());
            eprintln!("lft: pasted image -> {path}");
        }
    }
}

fn shell_quote(p: &str) -> String {
    if !p.is_empty()
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:,+".contains(c))
    {
        p.to_string()
    } else {
        format!("'{}'", p.replace('\'', "'\\''"))
    }
}

fn pty_send(wm: &Wm, bytes: &[u8]) {
    if let Some(fi) = wm.focused_idx() {
        let fd = wm.panes[fi].master;
        unsafe {
            libc::write(fd, bytes.as_ptr() as *const libc::c_void, bytes.len());
        }
    }
}

// ---------------------------------------------------------------------------
// Overlay rendering (portal chooser / screenshot selection)
// ---------------------------------------------------------------------------

fn draw_shot_sel_overlay(
    sel: &ShotSel,
    monitors: &mut [Monitor],
    fonts: &mut font::Fonts,
    accent: u32,
) {
    let mi = sel.monitor.min(monitors.len().saturating_sub(1));
    let mon = &mut monitors[mi];
    let w = mon.screen.width();
    let h = mon.screen.height();
    mon.buf.copy_from_slice(&sel.frozen[mi]);
    overlay::whiten(&mut mon.buf, 70);
    overlay::crosshair(&mut mon.buf, w, sel.cur, 0xffffff, 28);
    if let Some(p1) = sel.pt1 {
        let rect = norm_rect(p1, sel.cur);
        overlay::fill(&mut mon.buf, w, (rect.x, rect.y, rect.w, rect.h), accent, 36);
        overlay::outline(&mut mon.buf, w, (rect.x, rect.y, rect.w, rect.h), accent, 2);
    }
    let hint = if sel.pt1.is_some() {
        "enter = grab | space = re-point | esc = cancel"
    } else {
        "space = point 1 | arrows = cursor | enter = grab | esc = cancel"
    };
    let (cw, chh) = (fonts.cell_w.max(1), fonts.cell_h.max(1));
    let hint_w = hint.len() * cw;
    let hx = ((sel.cur.0 as i32 + 16).max(0) as usize).min(w.saturating_sub(hint_w + 2));
    let hy = sel.cur.1.min(h.saturating_sub(chh + 2));
    overlay::fill(&mut mon.buf, w, (hx, hy, hint_w, chh), 0x10131a, 220);
    overlay::text(&mut mon.buf, w, hx as i32, hy as i32, hint, 0xffffff, fonts);
    mon.screen.present(&mon.buf);
}

fn draw_chooser_overlay(
    ch: &Chooser,
    wm: &Wm,
    monitors: &mut [Monitor],
    fonts: &mut font::Fonts,
    accent: u32,
) {
    let mi = wm.active_monitor.min(monitors.len().saturating_sub(1));
    let mon = &mut monitors[mi];
    let w = mon.screen.width();
    let h = mon.screen.height();
    let (cw, chh) = (fonts.cell_w.max(1), fonts.cell_h.max(1));
    overlay::dim(&mut mon.buf, 110);
    let rows = ch.entries.len() + 1;
    let pad = 8usize;
    let title_w = (ch.title.chars().count() + 2) * cw;
    let panel_w = w
        .saturating_sub(40)
        .min((cw * 46).max(title_w))
        .max(160);
    let row_h = chh + 10;
    let panel_h = rows * row_h + 2 * pad;
    let px = w.saturating_sub(panel_w) / 2;
    let py = h.saturating_sub(panel_h) / 2;
    overlay::fill(&mut mon.buf, w, (px, py, panel_w, panel_h), 0x10131a, 235);
    overlay::outline(&mut mon.buf, w, (px, py, panel_w, panel_h), accent, 1);
    overlay::text(
        &mut mon.buf,
        w,
        (px + pad) as i32,
        (py + pad) as i32,
        &ch.title,
        accent,
        fonts,
    );
    for (i, e) in ch.entries.iter().enumerate() {
        let label = match e {
            ChooserEntry::Monitor(mi) => {
                format!("monitor {} ({}x{})", mi + 1, wm.monitors[*mi].w, wm.monitors[*mi].h)
            }
            ChooserEntry::Window(pi) => {
                let p = &wm.panes[*pi];
                let base = p
                    .command
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .rsplit('/')
                    .next()
                    .unwrap_or("");
                format!("window: {base} (m{})", p.monitor + 1)
            }
        };
        let ry = py + pad + (i + 1) * row_h;
        if i == ch.sel {
            overlay::fill(&mut mon.buf, w, (px + 2, ry, panel_w - 4, row_h), accent, 255);
            overlay::text(
                &mut mon.buf,
                w,
                (px + pad) as i32,
                (ry + 5) as i32,
                &label,
                0x10131a,
                fonts,
            );
        } else {
            overlay::text(
                &mut mon.buf,
                w,
                (px + pad) as i32,
                (ry + 5) as i32,
                &label,
                0xc8d0e0,
                fonts,
            );
        }
    }
    mon.screen.present(&mon.buf);
}

fn build_chooser(req: portal::PortalReq, wm: &Wm) -> Chooser {
    let kind = req.kind;
    let mut entries = Vec::new();
    for mi in 0..wm.monitors.len() {
        entries.push(ChooserEntry::Monitor(mi));
    }
    let (cw, ch) = cell_dims(wm);
    for mi in 0..wm.monitors.len() {
        for (idx, _r) in wm.compute_rects(mi, cw, ch) {
            entries.push(ChooserEntry::Window(idx));
        }
    }
    let title = match kind {
        portal::ReqKind::Screenshot => "portal: screenshot - pick source (up/down, enter)",
        portal::ReqKind::Stream => "portal: stream - pick source (up/down, enter)",
    }
    .to_string();
    Chooser {
        title,
        kind,
        entries,
        sel: 0,
        client: req.client,
    }
}

/// "~/x" -> "$HOME/x".
fn expand_tilde(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Ok(h) = std::env::var("HOME") {
            if !h.is_empty() {
                return format!("{h}/{rest}");
            }
        }
    }
    p.to_string()
}

/// Dump the composited monitor buffer as a PNG.
fn save_monitor_png(m: &Monitor, path: &str) -> std::io::Result<()> {
    let (w, h) = (m.screen.width(), m.screen.height());
    let mut rgb = Vec::with_capacity(w * h * 3);
    for &p in &m.buf {
        rgb.push(((p >> 16) & 0xff) as u8);
        rgb.push(((p >> 8) & 0xff) as u8);
        rgb.push((p & 0xff) as u8);
    }
    image::save_buffer(path, &rgb, w as u32, h as u32, image::ColorType::Rgb8)
        .map_err(|e| std::io::Error::other(e))
}

// ---------------------------------------------------------------------------
// Layout sync
// ---------------------------------------------------------------------------

fn sync_winsizes(wm: &mut Wm, layout_dirty: bool) -> bool {
    let cw = CELL_W.load(Ordering::Relaxed) as usize;
    let ch = CELL_H.load(Ordering::Relaxed) as usize;
    let mut any = layout_dirty;
    let rects = (0..wm.monitors.len())
        .flat_map(|m| wm.compute_rects(m, cw, ch))
        .collect::<Vec<(usize, layout::Rect)>>();
    for (idx, rect) in rects {
        let content = if wm.border_width > 0 {
            rect.inset(wm.border_width)
        } else {
            rect
        };
        let cols = content.cols(cw);
        let rows = content.rows(ch);
        let pane = &mut wm.panes[idx];
        let mut st = pane.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.term.cols != cols || st.term.rows != rows {
            pty::set_winsize(pane.master, cols as u16, rows as u16);
            let (fg, bg) = (st.term.fg, st.term.bg);
            st.term.resize(cols, rows, fg, bg);
            any = true;
        }
    }
    any
}

// ---------------------------------------------------------------------------
// Composition
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn compose_all(
    wm: &Wm,
    monitors: &mut [Monitor],
    fonts: &mut font::Fonts,
    atlas: &Arc<Mutex<GlyphAtlas>>,
    glyph_slots: &mut std::collections::HashMap<(char, usize), render::GlyphSlotInfo>,
    border: (u32, u32),
    perf: &mut Perf,
) {
    let cw = CELL_W.load(Ordering::Relaxed) as usize;
    let ch = CELL_H.load(Ordering::Relaxed) as usize;
    let t0 = Instant::now();
    let mut t_build = Duration::ZERO;
    let mut t_raster = Duration::ZERO;
    let mut t_present = Duration::ZERO;
    for (mi, mon) in monitors.iter_mut().enumerate() {
        let tb = Instant::now();
        let items = wm.compute_rects(mi, cw, ch);
        let frame = render::build_frame(
            wm,
            mi,
            &items,
            mon.bg_rgba.clone(),
            mon.bg_xrgb.clone(),
            fonts,
            atlas,
            glyph_slots,
            border,
        );
        t_build += tb.elapsed();
        let tr = Instant::now();
        // GPU path handles bg + solids + glyphs; frames that contain kitty
        // images fall back to the (identical-output) CPU rasteriser.
        let ok = match &mut mon.gpu {
            Some(g) if frame.images.is_empty() => g.render(&frame, &mut mon.buf),
            _ => false,
        };
        if !ok {
            render::raster_cpu(&frame, &mut mon.buf);
        }
        t_raster += tr.elapsed();
        let tp = Instant::now();
        mon.screen.present(&mon.buf);
        t_present += tp.elapsed();
    }
    if std::env::var("LFT_DEBUG").is_ok() {
        eprintln!(
            "lft-debug: compose build={:?} raster={:?} present={:?}",
            t_build, t_raster, t_present
        );
    }
    let dt = t0.elapsed();
    let us = dt.as_micros();
    perf.frames += 1;
    perf.total_us += us;
    perf.max_us = perf.max_us.max(us);
    let ms = dt.as_secs_f64() * 1000.0;
    perf.compose_ms.push(ms);
    if perf.compose_ms.len() > 4096 {
        perf.compose_ms.remove(0);
    }
}

fn perf_report(perf: &Perf, gpu_active: bool, ncpu: usize) {
    let f = perf.frames.max(1) as f64;
    let avg = perf.total_us as f64 / f / 1000.0;
    let max = perf.max_us as f64 / 1000.0;
    let mut sorted = perf.compose_ms.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p95 = sorted
        .get((sorted.len() as f64 * 0.95) as usize)
        .copied()
        .unwrap_or(0.0);
    println!(
        "lft-perf: frames={} avg_frame_ms={:.2} p95_ms={:.2} max_ms={:.2} fps_avg={:.1} renderer={} threads={}",
        perf.frames,
        avg,
        p95,
        max,
        1000.0 / avg.max(0.001),
        if gpu_active { "gpu" } else { "cpu" },
        ncpu,
    );
}

// ---------------------------------------------------------------------------
// Default binds
// ---------------------------------------------------------------------------

fn default_binds(cfg: &config::Config) -> Vec<config::Bind> {
    let mut d: Vec<(&str, &str, &str)> = vec![
        ("Ctrl+Alt+Return", "spawn", ""),
        ("Alt+Q", "kill", ""),
        ("Ctrl+Alt+Q", "quit", ""),
        ("Alt+H", "focus_left", ""),
        ("Alt+L", "focus_right", ""),
        ("Alt+K", "focus_up", ""),
        ("Alt+J", "focus_down", ""),
        ("Alt+Return", "popup", ""),
        ("Ctrl+Alt+O", "toggle_transparency", ""),
        // Print: interactive region shot (whitens screen, space/arrows/enter);
        // Ctrl+Print: instant full-monitor screenshots to disk.
        ("Print", "screenshot_region", ""),
        ("Ctrl+Print", "screenshot", ""),
        ("Ctrl+V", "paste", ""),
        ("Ctrl+Alt+S", "toggle_stream", ""),
        ("Alt+comma", "focus_monitor", "prev"),
        ("Alt+dot", "focus_monitor", "next"),
        ("Alt+Shift+comma", "send_to_monitor", "prev"),
        ("Alt+Shift+dot", "send_to_monitor", "next"),
    ];
    for n in 1..=9u32 {
        d.push((
            Box::leak(format!("Alt+{n}").into_boxed_str()),
            "focus_workspace",
            Box::leak(n.to_string().into_boxed_str()),
        ));
        d.push((
            Box::leak(format!("Alt+Shift+{n}").into_boxed_str()),
            "send_to_workspace",
            Box::leak(n.to_string().into_boxed_str()),
        ));
    }
    let mut out: Vec<config::Bind> = d
        .into_iter()
        .map(|(key, action, command)| config::Bind {
            key: key.into(),
            action: action.into(),
            command: command.into(),
        })
        .collect();
    for b in &cfg.binds {
        if let Some(slot) = out.iter_mut().find(|x| x.key == b.key) {
            *slot = b.clone();
        } else {
            out.push(b.clone());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// kitty image injection (test harness)
// ---------------------------------------------------------------------------

fn build_kitty_bytes(path: &str, cw: usize, ch: usize, cells_w: u32, cells_h: u32) -> Vec<u8> {
    let img = match image::ImageReader::open(path).and_then(|r| {
        r.decode()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
    }) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("lft: kitty image {path}: {e}");
            return Vec::new();
        }
    };
    let png = img
        .resize_exact(
            cells_w * cw as u32,
            cells_h * ch as u32,
            image::imageops::FilterType::Triangle,
        )
        .to_rgba8();
    let mut out = Vec::new();
    let enc = image::codecs::png::PngEncoder::new(&mut out);
    let _ = image::ImageEncoder::write_image(
        enc,
        png.as_raw(),
        png.width(),
        png.height(),
        image::ExtendedColorType::Rgba8,
    );
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&out);
    let bytes = b64.as_bytes();
    let chunk = 4096usize;
    let mut off = 0usize;
    let mut seq = Vec::new();
    while off < bytes.len() {
        let end = (off + chunk).min(bytes.len());
        let m = if end < bytes.len() { 1 } else { 0 };
        seq.push(format!(
            "\x1b_Ga=T,f=100,i=90,m={m};{}\x1b\\",
            &b64[off..end]
        ));
        off = end;
    }
    // move the cursor somewhere visible before placing
    seq.push(format!(
        "\x1b[10;3H\x1b_Ga=p,i=90,c={cells_w},r={cells_h}\x1b\\"
    ));
    let full: String = seq.concat();
    full.into_bytes()
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

fn main() {
    // subcommands: `lft clip ...` and `lft portal ...` are IPC clients, not
    // the compositor
    let argv: Vec<String> = std::env::args().collect();
    if argv.len() >= 2 {
        match argv[1].as_str() {
            "clip" => std::process::exit(clip::client_main(&argv[2..])),
            "portal" => std::process::exit(portal::client_main(&argv[2..])),
            _ => {}
        }
    }
    let args = parse_args();
    let cfg = config::Config::load(args.config.as_deref());
    // children spawned from lft inherit these so `lft clip` / `lft portal`
    // work straight from any pane
    std::env::set_var("LFT_CLIP_SOCKET", clip::socket_path());
    std::env::set_var(
        "LFT_PORTAL_SOCKET",
        portal::socket_path(&cfg.portal.clone().unwrap_or_default().socket),
    );
    term::DEFAULT_BG.store(
        if cfg.background_color != 0 {
            cfg.background_color
        } else {
            term::default_bg()
        },
        Ordering::Relaxed,
    );
    let headless = args.shot.is_some();
    let _ = START_T.set(std::time::Instant::now());
    let ncpu = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    // ---- screens: DRM multi-monitor first, fbdev fallback, PNG headless ----
    let mut monitors: Vec<Monitor> = Vec::new();
    if headless {
        let w: usize = std::env::var("LFT_TEST_W")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1280);
        let h: usize = std::env::var("LFT_TEST_H")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(800);
        let prefix = args.shot.clone().unwrap();
        for i in 0..args.monitors.max(1) {
            let path = std::path::PathBuf::from(format!("{prefix}-m{}.png", i + 1));
            monitors.push(Monitor {
                screen: Box::new(screen::PngScreen::new(w, h, path)),
                gpu: None,
                bg_xrgb: Arc::new(Vec::new()),
                bg_rgba: Arc::new(Vec::new()),
                buf: vec![0; w * h],
            });
        }
    } else if let Some(drm_screens) = screen_drm::DrmScreen::open_all() {
        if !drm_screens.is_empty() {
            for s in drm_screens {
                eprintln!(
                    "lft: drm monitor {} ({}x{})",
                    s.name(),
                    s.width(),
                    s.height()
                );
                let (w, h) = (s.width(), s.height());
                monitors.push(Monitor {
                    screen: Box::new(s),
                    gpu: None,
                    bg_xrgb: Arc::new(Vec::new()),
                    bg_rgba: Arc::new(Vec::new()),
                    buf: vec![0; w * h],
                });
            }
        }
    }
    if monitors.is_empty() && !headless {
        match fb::FbScreen::open() {
            Some(s) => {
                let (w, h) = (s.width(), s.height());
                monitors.push(Monitor {
                    screen: Box::new(s),
                    gpu: None,
                    bg_xrgb: Arc::new(Vec::new()),
                    bg_rgba: Arc::new(Vec::new()),
                    buf: vec![0; w * h],
                });
            }
            None => {
                eprintln!(
                    "lft: no display backend (DRM/fbdev unavailable; are you in the video group?)"
                );
                std::process::exit(1);
            }
        }
    }
    let geom: Vec<(usize, usize)> = monitors
        .iter()
        .map(|m| (m.screen.width(), m.screen.height()))
        .collect();
    eprintln!(
        "lft: {} monitor(s): {:?}",
        geom.len(),
        geom.iter()
            .map(|g| format!("{}x{}", g.0, g.1))
            .collect::<Vec<_>>()
    );

    // ---- wallpaper per monitor ----
    for (i, mon) in monitors.iter_mut().enumerate() {
        // same wallpaper on every monitor for now (config: background_image)
        let (xrgb, rgba) = render::build_background(
            &cfg.background_image,
            cfg.background_color,
            geom[i].0,
            geom[i].1,
        );
        mon.bg_xrgb = Arc::new(xrgb);
        mon.bg_rgba = Arc::new(rgba);
    }

    // ---- GPU (main rendering mode) ----
    let gpu_mode = cfg.gpu.to_ascii_lowercase();
    let mut gpu_active = false;
    if gpu_mode != "off" {
        let mut any_gpu = false;
        for mon in &mut monitors {
            mon.gpu = gpu::GpuRenderer::new();
            any_gpu |= mon.gpu.is_some();
        }
        gpu_active = any_gpu;
        if !any_gpu && gpu_mode == "on" {
            eprintln!("lft: gpu = on but no GL backend available");
            std::process::exit(1);
        }
        if any_gpu {
            eprintln!("lft: gpu compositing enabled");
        }
    }

    // ---- fonts ----
    let font_paths = if cfg.fonts.is_empty() {
        vec!["/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf".to_string()]
    } else {
        cfg.fonts.clone()
    };
    let mut fonts = match font::Fonts::load(&font_paths, cfg.font_size_px()) {
        Some(f) => f,
        None => {
            eprintln!("lft: no font loaded, exiting");
            std::process::exit(1);
        }
    };
    CELL_W.store(fonts.cell_w as u32, Ordering::Relaxed);
    CELL_H.store(fonts.cell_h as u32, Ordering::Relaxed);
    eprintln!("lft: cell {}x{}", fonts.cell_w, fonts.cell_h);

    let atlas = Arc::new(Mutex::new(GlyphAtlas::new(2048, 2048)));
    let mut glyph_slots: std::collections::HashMap<(char, usize), render::GlyphSlotInfo> =
        std::collections::HashMap::new();
    let (border_w, bcol, bact) = cfg.border_resolution();
    let border_colors = (bcol, bact);

    let mut wm = Wm::new(
        geom.clone(),
        if cfg.workspaces == 0 {
            9
        } else {
            cfg.workspaces as usize
        },
        cfg.gap as usize,
        if cfg.master_count == 0 {
            1
        } else {
            cfg.master_count as usize
        },
        if cfg.popup_size > 0.0 {
            cfg.popup_size
        } else {
            0.5
        },
        border_w,
    );

    // ---- event plumbing ----
    let (event_tx, event_rx) = mpsc::channel::<PaneEvent>();
    let wake_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    let mut poll = match Poll::new() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("lft: poll init: {e}");
            std::process::exit(1);
        }
    };
    let mut events = Events::with_capacity(64);
    let mut wake_src = SourceFd(&wake_fd);
    let _ = poll
        .registry()
        .register(&mut wake_src, Token(TOKEN_WAKE), Interest::READABLE);

    // ---- keyboard ----
    let mut kb = if headless {
        None
    } else {
        input::Keyboard::open()
    };
    if kb.is_none() && !headless {
        eprintln!("lft: no keyboard found in /dev/input (add yourself to the input group)");
        std::process::exit(1);
    }
    let mut kb_src = kb.as_mut().map(|k| SourceFd(&k.fd));
    if let Some(src) = kb_src.as_mut() {
        let _ = poll
            .registry()
            .register(src, Token(TOKEN_KB), Interest::READABLE);
    }

    let binds = default_binds(&cfg);
    let bind_table = input::BindTable::build(&binds);
    if std::env::var("LFT_DEBUG").is_ok() {
        eprintln!("lft-debug: rules={:?}", cfg.rules);
    }
    let shell = cfg.shell_or_default();

    // ---- initial panes ----
    let (mcols, mrows) = {
        let cw = fonts.cell_w;
        let ch = fonts.cell_h;
        let m = &wm.monitors[0];
        ((m.w / cw.max(1) / 2).max(20), (m.h / ch.max(1) / 2).max(10))
    };
    let mut layout_dirty = true;
    if args.spawns.is_empty() {
        spawn_pane(
            &mut wm, &cfg, &shell, &shell, true, false, None, wake_fd, &event_tx, mcols, mrows,
        );
    } else {
        for cmd in &args.spawns {
            spawn_pane(
                &mut wm, &cfg, cmd, &shell, false, false, None, wake_fd, &event_tx, mcols, mrows,
            );
        }
    }
    // autostart (detached, no pty)
    for cmd in &cfg.autostart {
        pty::spawn_detached(cmd);
    }

    // ---- screencast server (optional) ----
    let mut streamer: Option<stream::Streamer> = None;
    let scfg = cfg.stream.clone().unwrap_or_default();
    if scfg.port != 0 && scfg.autostart {
        let dims: Vec<(usize, usize)> = monitors
            .iter()
            .map(|m| (m.screen.width(), m.screen.height()))
            .collect();
        streamer = stream::Streamer::start(&scfg, &dims);
    }

    // ---- clipboard IPC (always on) + minimal xdg-desktop-portal ----
    clip::serve();
    let pcfg = cfg.portal.clone().unwrap_or_default();
    let portal = if pcfg.enabled {
        portal::Portal::start(&pcfg, &scfg.audio_cmd_eff(), wake_fd)
    } else {
        None
    };

    eprintln!("lft: running, Ctrl+Alt+Return = spawn shell, Alt+Q = kill pane, Ctrl+Alt+Q = quit");

    // ---- scheduled CLI events (test harness) ----
    let mut scheduled: Vec<(Instant, CliEvent)> = args
        .events
        .iter()
        .map(|(ms, e)| (Instant::now() + Duration::from_millis(*ms), (*e).clone()))
        .collect();
    scheduled.sort_by_key(|(t, _)| *t);

    let mut perf = Perf {
        frames: 0,
        total_us: 0,
        max_us: 0,
        compose_ms: Vec::new(),
    };
    let mut loop_i: u64 = 0;
    let frame_interval = Duration::from_millis(if cfg.max_fps == 0 {
        16
    } else {
        1000 / cfg.max_fps as u64
    });
    let mut last_present = Instant::now() - frame_interval;
    let start = Instant::now();
    let test_end = headless.then(|| start + Duration::from_millis(args.test_ms));
    let mut mode = UiMode::Normal;
    let mut ui_dirty = false;

    'main: loop {
        if let Some(end) = test_end {
            if Instant::now() >= end {
                break 'main;
            }
        }
        let now = Instant::now();
        let timeout = frame_interval
            .checked_sub(now - last_present)
            .unwrap_or(Duration::from_millis(0))
            .max(Duration::from_millis(1));
        match poll.poll(&mut events, Some(timeout)) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("lft: poll: {e}");
                break;
            }
        }

        for ev in events.iter() {
            match ev.token().0 {
                TOKEN_KB => {
                    if let Some(k) = kb.as_mut() {
                        for raw in k.poll() {
                            match process_key(
                                &raw,
                                &mut mode,
                                &mut wm,
                                &cfg,
                                &mut monitors,
                                &mut fonts,
                                &portal,
                                &binds,
                                &bind_table,
                                &mut layout_dirty,
                                &mut streamer,
                                &event_tx,
                                wake_fd,
                                &shell,
                            ) {
                                Outcome::Quit => break 'main,
                                Outcome::Handled => {}
                            }
                            if !matches!(mode, UiMode::Normal) {
                                ui_dirty = true;
                            }
                        }
                    }
                }
                TOKEN_WAKE => {
                    // drain eventfd + channel
                    let mut b = [0u8; 8];
                    unsafe {
                        libc::read(wake_fd, b.as_mut_ptr() as *mut libc::c_void, 8);
                    }
                    while let Ok(PaneEvent::Dead(pid)) = event_rx.try_recv() {
                        if std::env::var("LFT_DEBUG").is_ok() {
                            eprintln!(
                                "lft-debug: pane pid {pid} died at {} ms",
                                start.elapsed().as_millis()
                            );
                        }
                        if let Some(idx) = wm.panes.iter().position(|p| p.pid == pid) {
                            let mut pane = wm.remove_pane(idx);
                            layout_dirty = true;
                            for pl in {
                                let st =
                                    pane.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                                st.term.images.iter().map(|p| p.id).collect::<Vec<_>>()
                            } {
                                render::drop_kitty_image(pl);
                            }
                            // detach the reader's Arc (reader threads own their
                            // clone until EOF; nothing else uses it afterwards)
                            let _ = pane.shared.clone();
                        }
                    }
                }
                _ => {}
            }
        }

        // portal requests -> chooser popup (one at a time, queued)
        if matches!(mode, UiMode::Normal) {
            if let Some(p) = &portal {
                if let Some(req) = p.take_request() {
                    mode = UiMode::Chooser(build_chooser(req, &wm));
                    ui_dirty = true;
                }
            }
        }

        // scheduled test events
        while scheduled
            .first()
            .map(|(t, _)| *t <= Instant::now())
            .unwrap_or(false)
        {
            let (_, ev) = scheduled.remove(0);
            match ev {
                CliEvent::Key(key) => {
                    if let Some(pb) = input::parse_bind(&key) {
                        let raw = input::RawKey {
                            code: pb.code,
                            value: 1,
                            mods: input::Mods {
                                shift: pb.mods & 1 != 0,
                                alt: pb.mods & 2 != 0,
                                ctrl: pb.mods & 4 != 0,
                                meta: pb.mods & 8 != 0,
                            },
                            caps: false,
                        };
                        match process_key(
                            &raw,
                            &mut mode,
                            &mut wm,
                            &cfg,
                            &mut monitors,
                            &mut fonts,
                            &portal,
                            &binds,
                            &bind_table,
                            &mut layout_dirty,
                            &mut streamer,
                            &event_tx,
                            wake_fd,
                            &shell,
                        ) {
                            Outcome::Quit => break 'main,
                            Outcome::Handled => {}
                        }
                        if !matches!(mode, UiMode::Normal) {
                            ui_dirty = true;
                        }
                    }
                }
                CliEvent::Send(text) => {
                    if let Some(fi) = wm.focused_idx() {
                        let fd = wm.panes[fi].master;
                        let s = format!("{text}\n");
                        unsafe {
                            libc::write(fd, s.as_ptr() as *const libc::c_void, s.len());
                        }
                    }
                }
                CliEvent::Snap(prefix) => {
                    if std::env::var("LFT_DEBUG").is_ok() {
                        eprintln!("lft-debug: active_monitor={} wm_state:", wm.active_monitor);
                        for (mi, m) in wm.monitors.iter().enumerate() {
                            for (wi, w) in m.workspaces.iter().enumerate() {
                                if !w.panes.is_empty() || wi == m.active_ws {
                                    eprintln!(
                                        "  mon{mi} ws{wi} (active={}) panes={:?} focused={}",
                                        wi == m.active_ws,
                                        w.panes,
                                        w.focused
                                    );
                                }
                            }
                        }
                        for p in &wm.panes {
                            eprintln!(
                                "  pane id={} mon={} ws={} cmd={}",
                                p.id, p.monitor, p.workspace, p.command
                            );
                        }
                    }
                    for (i, mon) in monitors.iter_mut().enumerate() {
                        mon.screen.save_to(&format!("{prefix}-m{}.png", i + 1));
                    }
                    println!("lft: snapshot at {} ms", start.elapsed().as_millis());
                }
                CliEvent::Kitty(path) => {
                    // feed the APC directly into the focused pane's grid
                    // (simulates a child program printing the sequence)
                    if let Some(fi) = wm.focused_idx() {
                        let bytes = build_kitty_bytes(&path, fonts.cell_w, fonts.cell_h, 24, 12);
                        let pane = &wm.panes[fi];
                        let mut st = pane.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                        let TermState { parser, term } = &mut *st;
                        term.feed(parser, &bytes);
                        drop(st);
                        pane.mark_dirty();
                    }
                }
            }
        }

        // reap children
        for pid in pty::reap_children() {
            if let Some(idx) = wm.panes.iter().position(|p| p.pid == pid) {
                wm.panes[idx].pid = -1; // child gone; reader thread will EOF soon
            }
        }

        // drain pane output queues (bounded per frame)
        {
            let _td = Instant::now();
            const PARSE_BUDGET: usize = 512 * 1024;
            let mut budget = PARSE_BUDGET;
            for p in &wm.panes {
                if budget == 0 {
                    break;
                }
                let mut remaining: Vec<Vec<u8>> = Vec::new();
                {
                    let mut q = p.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                    while budget > 0 {
                        let Some(chunk) = q.pop_front() else { break };
                        budget = budget.saturating_sub(chunk.len());
                        remaining.push(chunk);
                    }
                }
                if remaining.is_empty() {
                    continue;
                }
                let mut st = p.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let TermState { parser, term } = &mut *st;
                for chunk in remaining {
                    term.feed(parser, &chunk);
                }
                drop(st);
            }
        }

        if std::env::var("LFT_DEBUG").is_ok() {
            static LAST: std::sync::Mutex<Option<(Instant, u64)>> = std::sync::Mutex::new(None);
            let mut g = LAST.lock().unwrap_or_else(|e| e.into_inner());
            let (t0, f0) = g.unwrap_or((Instant::now(), perf.frames));
            let dt = t0.elapsed().as_secs_f64();
            if dt > 0.5 && perf.frames > f0 {
                eprintln!(
                    "lft-debug: loop period={dt:.3}s frames+={} fps={:.1}",
                    perf.frames - f0,
                    (perf.frames - f0) as f64 / dt
                );
                *g = Some((Instant::now(), perf.frames));
            } else if g.is_none() {
                *g = Some((Instant::now(), perf.frames));
            }
        }

        // relayout
        if layout_dirty {
            layout_dirty = sync_winsizes(&mut wm, layout_dirty);
        }

        // redraw at capped fps
        let any_dirty = wm
            .panes
            .iter()
            .any(|p| p.shared.dirty.load(Ordering::Relaxed));
        if std::env::var("LFT_DEBUG").is_ok() && loop_i % 500 == 0 {
            eprintln!(
                "lft-debug: iter={loop_i} any_dirty={any_dirty} since_present={:?} frames={}",
                last_present.elapsed(),
                perf.frames
            );
        }
        loop_i += 1;
        if any_dirty && last_present.elapsed() >= frame_interval {
            if !matches!(mode, UiMode::ShotSel(_)) {
                compose_all(
                    &mut wm,
                    &mut monitors,
                    &mut fonts,
                    &atlas,
                    &mut glyph_slots,
                    border_colors,
                    &mut perf,
                );
                for p in &wm.panes {
                    p.shared.dirty.store(false, Ordering::Relaxed);
                }
                if let Some(s) = &streamer {
                    for (mi, mon) in monitors.iter().enumerate() {
                        s.publish(mi, &mon.buf);
                    }
                }
                // portal screencast sessions: push the picked source's frame
                if let Some(p) = &portal {
                    for (sid, src) in p.sources() {
                        match src {
                            portal::Source::Monitor(mi) => {
                                if let Some(m) = monitors.get(mi) {
                                    p.push_frame(sid, &m.buf, m.screen.width());
                                } else {
                                    p.drop_session(sid);
                                }
                            }
                            portal::Source::Pane(pid) => {
                                if let Some(pi) =
                                    wm.panes.iter().position(|x| x.id == pid)
                                {
                                    if let Some((mi, rect)) = pane_rect(&wm, pi) {
                                        let m = &monitors[mi];
                                        let crop = portal::crop_xrgb(
                                            &m.buf,
                                            m.screen.width(),
                                            rect,
                                        );
                                        p.push_frame(sid, &crop, rect.w);
                                    } else {
                                        p.drop_session(sid);
                                    }
                                } else {
                                    p.drop_session(sid);
                                }
                            }
                        }
                    }
                }
                last_present = Instant::now();
                if !matches!(mode, UiMode::Normal) {
                    ui_dirty = true; // re-apply the overlay on the fresh frame
                }
            }
        }
        if ui_dirty {
            ui_dirty = false;
            match &mut mode {
                UiMode::ShotSel(sel) => {
                    draw_shot_sel_overlay(sel, &mut monitors, &mut fonts, border_colors.1);
                }
                UiMode::Chooser(ch) => {
                    draw_chooser_overlay(ch, &wm, &mut monitors, &mut fonts, border_colors.1);
                }
                UiMode::Normal => {}
            }
        }

        if wm.panes.is_empty() {
            break 'main;
        }
    }

    // save screenshots (headless)
    if args.shot.is_some() {
        for mon in &monitors {
            mon.screen.save();
        }
    }

    for p in &wm.panes {
        pty::kill_child(p.pid);
    }
    clip::cleanup();
    if args.perf {
        perf_report(&perf, gpu_active, ncpu);
    }
    let _ = std::io::stdout().flush();
}
