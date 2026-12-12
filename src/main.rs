// SPDX-License-Identifier: GPL-3.0-only
//! lft — lightweight framebuffer terminal.
//! No X11/Wayland: reads /dev/fb0 directly, evdev keyboards, vte grid,
//! fontdue rendering, kitty graphics, master/stack tiling, popups.

mod config;
mod fb;
mod font;
mod input;
mod layout;
mod pty;
mod render;
mod term;

use layout::Pane;
use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Token};
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

pub static CELL_W: AtomicU32 = AtomicU32::new(8);
pub static CELL_H: AtomicU32 = AtomicU32::new(16);

const TOKEN_KB: usize = 1;
const TOKEN_PTY_BASE: usize = 100;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut cfg_path: Option<&str> = None;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--config" && i + 1 < args.len() {
            cfg_path = Some(&args[i + 1]);
            i += 1;
        }
        i += 1;
    }

    let cfg = config::Config::load(cfg_path);
    term::DEFAULT_BG.store(if cfg.background_color != 0 { cfg.background_color } else { term::default_bg() }, Ordering::Relaxed);

    let mut screen = match fb::FbScreen::open() {
        Some(s) => s,
        None => {
            eprintln!("lft: cannot open framebuffer (are you in the video group?)");
            std::process::exit(1);
        }
    };
    let (sw, sh) = (screen.width, screen.height);
    eprintln!("lft: framebuffer {}x{}", sw, sh);

    let bg = render::build_background(&cfg.background_image, cfg.background_color, sw, sh);
    let mut frame = bg.clone();

    let font_paths = if cfg.fonts.is_empty() {
        vec![
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf".to_string(),
        ]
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

    let gap = cfg.gap as usize;
    let master_count = if cfg.master_count == 0 { 1 } else { cfg.master_count as usize };
    let mut lay = layout::Layout::new(sw, sh, gap, master_count, cfg.popup_size);
    let binds = default_binds(&cfg);
    let bind_table = input::BindTable::build(&binds);
    let opacity_default = if cfg.opacity == 0 { 255 } else { cfg.opacity };

    let mut poll = match Poll::new() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("lft: poll init: {e}");
            std::process::exit(1);
        }
    };
    let mut events = Events::with_capacity(64);

    let mut kb = match input::Keyboard::open() {
        Some(k) => k,
        None => {
            eprintln!("lft: no keyboard, exiting");
            std::process::exit(1);
        }
    };
    // register all keyboard fds under consecutive tokens (they are polled as a group;
    // readable on any of them triggers poll of all)
    let mut kb_src = SourceFd(&kb.fd);
    if let Err(e) = poll.registry().register(&mut kb_src, Token(TOKEN_KB), Interest::READABLE) {
        eprintln!("lft: keyboard register: {e}");
    }
    // note: additional keyboards are drained in poll() via WouldBlock; only the
    // first fd is epoll-driven. Acceptable for the MVP.

    let mut next_pane_id: u32 = 1;
    let mut registered: HashMap<u32, ()> = HashMap::new();
    let mut layout_dirty = true;

    // first shell
    let shell = cfg.shell_or_default();
    spawn_pane(
        &mut lay, &mut poll, &mut next_pane_id, &shell, &shell, true, false,
        opacity_default, &mut registered, &mut layout_dirty,
    );

    // autostart (detached, no pty)
    for cmd in &cfg.autostart {
        pty::spawn_detached(cmd);
    }

    eprintln!("lft: running, Ctrl+Alt+Return = spawn shell, Alt+Q = kill pane, Ctrl+Alt+Q = quit");

    let mut pty_buf = vec![0u8; 65536];
    'main: loop {
        match poll.poll(&mut events, Some(Duration::from_millis(25))) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("lft: poll: {e}");
                break;
            }
        }

        for ev in events.iter() {
            let tok = ev.token().0;
            if tok == TOKEN_KB {
                for raw in kb.poll() {
                    if let Some(bind_idx) = bind_table.match_key(&raw) {
                        let action = binds[bind_idx].action.as_str();
                        let cmd = binds[bind_idx].command.clone();
                        let ok = exec_action(
                            action, &cmd, &mut lay, &mut poll, &mut next_pane_id, &shell,
                            opacity_default, &mut registered, &mut layout_dirty,
                        );
                        if matches!(ok, ActionOutcome::Quit) {
                            break 'main;
                        }
                    } else if let Some(bytes) = input::to_pty_bytes(&raw) {
                        let fi = lay.focused_idx();
                        if fi < lay.panes.len() {
                            let fd = lay.panes[fi].master;
                            unsafe {
                                libc::write(fd, bytes.as_ptr() as *const libc::c_void, bytes.len());
                            }
                        }
                    }
                }
            } else if tok >= TOKEN_PTY_BASE {
                let pane_id = (tok - TOKEN_PTY_BASE) as u32;
                let fi = lay.panes.iter().position(|p| p.id == pane_id);
                if let Some(idx) = fi {
                    let fd = lay.panes[idx].master;
                    let n = unsafe {
                        libc::read(fd, pty_buf.as_mut_ptr() as *mut libc::c_void, pty_buf.len())
                    };
                    if n < 0 {
                        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                        if err != libc::EAGAIN && err != libc::EINTR {
                            lay.panes[idx].dead = true;
                            layout_dirty = true;
                        }
                    } else if n == 0 {
                        lay.panes[idx].dead = true;
                        layout_dirty = true;
                    } else {
                        let pane = &mut lay.panes[idx];
                        let buf = &pty_buf[..n as usize];
                        pane.term.feed(&mut pane.parser, buf);
                        pane.term.dirty = true;
                    }
                }
            }
        }

        // reap children, drop dead panes
        let exited = pty::reap_children();
        for pid in &exited {
            if let Some(idx) = lay.panes.iter().position(|p| p.pid == *pid) {
                lay.panes[idx].dead = true;
            }
        }
        let dead: Vec<usize> = lay
            .panes
            .iter()
            .enumerate()
            .filter(|(_, p)| p.dead)
            .map(|(i, _)| i)
            .collect();
        for idx in dead.into_iter().rev() {
            let mut pane = lay.panes.swap_remove(idx);
            layout_dirty = true;
            let mut src = SourceFd(&pane.master);
            let _ = poll.registry().deregister(&mut src);
            unsafe { libc::close(pane.master) };
            // drop remaining kitty images owned by this pane
            for pl in pane.term.images.drain(..) {
                render::drop_kitty_image(pl.id);
            }
        }
        if lay.panes.is_empty() {
            break 'main;
        }
        // refocus
        if lay.focused >= lay.panes.len() {
            lay.focused = lay.panes.len() - 1;
        }

        // relayout if needed
        if layout_dirty {
            sync_layout(&mut lay, &fonts);
            layout_dirty = false;
        }

        // redraw
        let any_dirty = lay.panes.iter().any(|p| p.term.dirty);
        if any_dirty {
            render::compose(&mut frame, sw, &bg, &lay, &mut fonts);
            screen.present(&frame);
            for p in &mut lay.panes {
                p.term.dirty = false;
            }
        }
    }

    for p in &lay.panes {
        pty::kill_child(p.pid);
    }
    let _ = std::io::stdout().flush();
}

enum ActionOutcome {
    Handled,
    Quit,
}

#[allow(clippy::too_many_arguments)]
fn exec_action(
    action: &str,
    command: &str,
    lay: &mut layout::Layout,
    poll: &mut Poll,
    next_pane_id: &mut u32,
    shell: &str,
    default_opacity: u8,
    registered: &mut HashMap<u32, ()>,
    layout_dirty: &mut bool,
) -> ActionOutcome {
    match action {
        "quit" => ActionOutcome::Quit,
        "kill" => {
            lay.kill_focused();
            ActionOutcome::Handled
        }
        "focus_left" | "focus_prev" => {
            lay.focus(-1, 0);
            ActionOutcome::Handled
        }
        "focus_right" | "focus_next" => {
            lay.focus(1, 0);
            ActionOutcome::Handled
        }
        "focus_up" => {
            lay.focus(0, -1);
            ActionOutcome::Handled
        }
        "focus_down" => {
            lay.focus(0, 1);
            ActionOutcome::Handled
        }
        "spawn" => {
            let cmd = if command.is_empty() { shell } else { command };
            let is_shell = command.is_empty();
            spawn_pane(
                lay, poll, next_pane_id, cmd, shell, is_shell, false,
                default_opacity, registered, layout_dirty,
            );
            ActionOutcome::Handled
        }
        "popup" => {
            let cmd = if command.is_empty() { shell } else { command };
            let is_shell = command.is_empty();
            spawn_pane(
                lay, poll, next_pane_id, cmd, shell, is_shell, true,
                255, registered, layout_dirty,
            );
            ActionOutcome::Handled
        }
        "toggle_transparency" => {
            let i = lay.focused_idx();
            if i < lay.panes.len() {
                lay.panes[i].opacity = if lay.panes[i].opacity == 255 {
                    default_opacity
                } else {
                    255
                };
                *layout_dirty = true;
            }
            ActionOutcome::Handled
        }
        other => {
            eprintln!("lft: unknown action: {other}");
            ActionOutcome::Handled
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_pane(
    lay: &mut layout::Layout,
    poll: &mut Poll,
    next_pane_id: &mut u32,
    command: &str,
    shell: &str,
    is_shell: bool,
    floating: bool,
    opacity: u8,
    registered: &mut HashMap<u32, ()>,
    layout_dirty: &mut bool,
) {
    // provisional grid size; corrected on next relayout
    let cols = 80usize;
    let rows = 24usize;
    let (fg, bg) = (term::default_fg(), term::default_bg());
    let (master, pid) = match pty::spawn_pty(cols as u16, rows as u16, command, shell, is_shell) {
        Some(x) => x,
        None => return,
    };
    let pane = Pane {
        id: *next_pane_id,
        pid,
        master,
        parser: vte::Parser::new(),
        term: term::Term::new(cols, rows, fg, bg),
        opacity,
        floating,
        dead: false,
        command: command.to_string(),
    };
    lay.panes.push(pane);
    lay.focused = lay.panes.len() - 1;
    let mut src = SourceFd(&master);
    let tok = Token(TOKEN_PTY_BASE + *next_pane_id as usize);
    if let Err(e) = poll.registry().register(&mut src, tok, Interest::READABLE) {
        eprintln!("lft: register pty: {e}");
    }
    registered.insert(*next_pane_id, ());
    *next_pane_id += 1;
    *layout_dirty = true;
}

fn sync_layout(lay: &mut layout::Layout, fonts: &font::Fonts) {
    let rects = lay.compute_rects(fonts.cell_w, fonts.cell_h);
    for (i, p) in lay.panes.iter_mut().enumerate() {
        let cols = rects[i].cols(fonts.cell_w);
        let rows = rects[i].rows(fonts.cell_h);
        if p.term.cols != cols || p.term.rows != rows {
            pty::set_winsize(p.master, cols as u16, rows as u16);
            p.term.resize(cols, rows, p.term.fg, p.term.bg);
        }
    }
}

/// Merge user binds over a sane default set.
fn default_binds(cfg: &config::Config) -> Vec<config::Bind> {
    let defaults = vec![
        ("Ctrl+Alt+Return", "spawn", ""),
        ("Alt+Q", "kill", ""),
        ("Ctrl+Alt+Q", "quit", ""),
        ("Alt+H", "focus_left", ""),
        ("Alt+L", "focus_right", ""),
        ("Alt+K", "focus_up", ""),
        ("Alt+J", "focus_down", ""),
        ("Alt+Return", "popup", ""),
        ("Ctrl+Alt+O", "toggle_transparency", ""),
    ];
    let mut out: Vec<config::Bind> = Vec::new();
    for (key, action, command) in defaults {
        out.push(config::Bind {
            key: key.into(),
            action: action.into(),
            command: command.into(),
        });
    }
    // user binds: same action replaces default binding of the same key
    for b in &cfg.binds {
        if let Some(slot) = out.iter_mut().find(|x| x.key == b.key) {
            *slot = b.clone();
        } else {
            out.push(b.clone());
        }
    }
    out
}
