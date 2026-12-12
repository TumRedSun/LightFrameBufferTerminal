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

mod config;
mod fb;
mod font;
mod frame;
mod gpu;
mod input;
mod layout;
mod pty;
mod render;
mod screen;
mod screen_drm;
mod stream;
mod term;

use frame::GlyphAtlas;
use layout::{Pane, PaneShared, TermState, Wm};
use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Token};
use screen::Screen;
use std::io::Write;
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
        ("Print", "screenshot", ""),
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
    let args = parse_args();
    let cfg = config::Config::load(args.config.as_deref());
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
                            if let Some(bind_idx) = bind_table.match_key(&raw) {
                                let b = &binds[bind_idx];
                                match exec_action(
                                    b.action.as_str(),
                                    &b.command,
                                    &mut wm,
                                    &cfg,
                                    &shell,
                                    wake_fd,
                                    &event_tx,
                                    &mut layout_dirty,
                                    &monitors,
                                    &mut streamer,
                                ) {
                                    Outcome::Quit => break 'main,
                                    Outcome::Handled => {}
                                }
                            } else if let Some(bytes) = input::to_pty_bytes(&raw) {
                                if let Some(fi) = wm.focused_idx() {
                                    let fd = wm.panes[fi].master;
                                    unsafe {
                                        libc::write(
                                            fd,
                                            bytes.as_ptr() as *const libc::c_void,
                                            bytes.len(),
                                        );
                                    }
                                }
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
                        if let Some(bind_idx) = bind_table.match_key(&raw) {
                            let b = &binds[bind_idx];
                            match exec_action(
                                b.action.as_str(),
                                &b.command,
                                &mut wm,
                                &cfg,
                                &shell,
                                wake_fd,
                                &event_tx,
                                &mut layout_dirty,
                                &monitors,
                                &mut streamer,
                            ) {
                                Outcome::Quit => break 'main,
                                Outcome::Handled => {}
                            }
                        } else if let Some(bytes) = input::to_pty_bytes(&raw) {
                            if let Some(fi) = wm.focused_idx() {
                                let fd = wm.panes[fi].master;
                                unsafe {
                                    libc::write(
                                        fd,
                                        bytes.as_ptr() as *const libc::c_void,
                                        bytes.len(),
                                    );
                                }
                            }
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
            last_present = Instant::now();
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
    if args.perf {
        perf_report(&perf, gpu_active, ncpu);
    }
    let _ = std::io::stdout().flush();
}
