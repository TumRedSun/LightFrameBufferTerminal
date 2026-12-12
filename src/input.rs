// SPDX-License-Identifier: GPL-3.0-only
//! Keyboard input via evdev: US-layout mapping, modifiers, caps lock,
//! escape sequences, and config bind matching.

use evdev::{Device, EventType, Key};
use std::collections::HashMap;
use std::os::unix::io::AsRawFd;

#[derive(Default, Clone, Copy)]
pub struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

impl Mods {
    /// Proper bitmask: bit0 shift, bit1 alt, bit2 ctrl, bit3 meta (0 = none).
    pub fn mask(&self) -> u8 {
        let mut m = 0u8;
        if self.shift {
            m |= 1;
        }
        if self.alt {
            m |= 2;
        }
        if self.ctrl {
            m |= 4;
        }
        if self.meta {
            m |= 8;
        }
        m
    }
}

#[derive(Clone)]
pub struct RawKey {
    pub code: u16,
    pub value: i32, // 0 release, 1 press, 2 repeat
    pub mods: Mods,
    pub caps: bool,
}

pub struct Keyboard {
    pub fd: i32,
    devices: Vec<Device>,
    mods: Mods,
    caps: bool,
}

impl Keyboard {
    pub fn open() -> Option<Keyboard> {
        let mut devices = Vec::new();
        let dir = std::fs::read_dir("/dev/input").ok()?;
        for entry in dir.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("event") {
                continue;
            }
            let path = entry.path();
            let dev = match Device::open(&path) {
                Ok(d) => d,
                Err(_) => continue,
            };
            let is_keyboard = dev
                .supported_keys()
                .map(|ks| ks.contains(Key::KEY_A) && ks.contains(Key::KEY_SPACE))
                .unwrap_or(false);
            if !is_keyboard {
                continue;
            }
            let dev = dev;
            // no EVIOCGRAB by default: if lft crashes, the system must stay usable.
            // non-blocking so fetch_events never stalls the event loop
            let fd = dev.as_raw_fd();
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL, 0);
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                // kernel-level auto-repeat: 400 ms delay, ~30 Hz (EVIOCSREP)
                let rep = [400i32, 33];
                libc::ioctl(fd, 0x40084503, rep.as_ptr());
            }
            devices.push(dev);
        }
        if devices.is_empty() {
            eprintln!("lft: no keyboard found in /dev/input (add yourself to the input group)");
            return None;
        }
        let fd = devices[0].as_raw_fd();
        Some(Keyboard {
            fd,
            devices,
            mods: Mods::default(),
            caps: false,
        })
    }

    /// Poll all keyboards, return key events.
    pub fn poll(&mut self) -> Vec<RawKey> {
        let mut out = Vec::new();
        for dev in &mut self.devices {
            match dev.fetch_events() {
                Ok(events) => {
                    for ev in events {
                        if ev.event_type() != EventType::KEY {
                            continue;
                        }
                        let code = ev.code();
                        let value = ev.value();
                        match code {
                            c if c == Key::KEY_LEFTCTRL.code()
                                || c == Key::KEY_RIGHTCTRL.code() =>
                            {
                                self.mods.ctrl = value != 0;
                                continue;
                            }
                            c if c == Key::KEY_LEFTALT.code() || c == Key::KEY_RIGHTALT.code() => {
                                self.mods.alt = value != 0;
                                continue;
                            }
                            c if c == Key::KEY_LEFTSHIFT.code()
                                || c == Key::KEY_RIGHTSHIFT.code() =>
                            {
                                self.mods.shift = value != 0;
                                continue;
                            }
                            c if c == Key::KEY_LEFTMETA.code()
                                || c == Key::KEY_RIGHTMETA.code() =>
                            {
                                self.mods.meta = value != 0;
                                continue;
                            }
                            c if c == Key::KEY_CAPSLOCK.code() => {
                                if value == 1 {
                                    self.caps = !self.caps;
                                }
                                continue;
                            }
                            _ => {}
                        }
                        out.push(RawKey {
                            code,
                            value,
                            mods: self.mods,
                            caps: self.caps,
                        });
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => {}
            }
        }
        out
    }
}

/// Map a raw key event to bytes for the PTY, or None if unmapped.
pub fn to_pty_bytes(ev: &RawKey) -> Option<Vec<u8>> {
    if ev.value == 0 {
        return None; // release
    }
    let m = ev.mods;

    // Escape sequences for special keys
    if let Some(seq) = special_seq(ev) {
        return Some(seq);
    }

    let info = key_char(ev.code)?;
    let ch = if m.shift ^ ev.caps {
        info.shift
    } else {
        info.base
    };

    // Ctrl combos
    if m.ctrl {
        let lower = info.base.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower == ' ' {
            let mut bytes = vec![lower.to_ascii_uppercase() as u8 - b'A' + 1];
            if m.alt {
                bytes.insert(0, b'\x1b');
            }
            return Some(bytes);
        }
        if lower == '@' {
            return Some(vec![0]);
        }
        return None;
    }

    let mut bytes = ch.to_string().into_bytes();
    if m.alt {
        bytes.insert(0, b'\x1b');
    }
    Some(bytes)
}

struct KeyChar {
    base: char,
    shift: char,
}

fn key_char(code: u16) -> Option<KeyChar> {
    let k = |kk: Key| kk.code();
    let t = |base: char, shift: char| KeyChar { base, shift };
    let table: &[(u16, KeyChar)] = &[
        (k(Key::KEY_1), t('1', '!')),
        (k(Key::KEY_2), t('2', '@')),
        (k(Key::KEY_3), t('3', '#')),
        (k(Key::KEY_4), t('4', '$')),
        (k(Key::KEY_5), t('5', '%')),
        (k(Key::KEY_6), t('6', '^')),
        (k(Key::KEY_7), t('7', '&')),
        (k(Key::KEY_8), t('8', '*')),
        (k(Key::KEY_9), t('9', '(')),
        (k(Key::KEY_0), t('0', ')')),
        (k(Key::KEY_MINUS), t('-', '_')),
        (k(Key::KEY_EQUAL), t('=', '+')),
        (k(Key::KEY_GRAVE), t('`', '~')),
        (k(Key::KEY_Q), t('q', 'Q')),
        (k(Key::KEY_W), t('w', 'W')),
        (k(Key::KEY_E), t('e', 'E')),
        (k(Key::KEY_R), t('r', 'R')),
        (k(Key::KEY_T), t('t', 'T')),
        (k(Key::KEY_Y), t('y', 'Y')),
        (k(Key::KEY_U), t('u', 'U')),
        (k(Key::KEY_I), t('i', 'I')),
        (k(Key::KEY_O), t('o', 'O')),
        (k(Key::KEY_P), t('p', 'P')),
        (k(Key::KEY_LEFTBRACE), t('[', '{')),
        (k(Key::KEY_RIGHTBRACE), t(']', '}')),
        (k(Key::KEY_BACKSLASH), t('\\', '|')),
        (k(Key::KEY_A), t('a', 'A')),
        (k(Key::KEY_S), t('s', 'S')),
        (k(Key::KEY_D), t('d', 'D')),
        (k(Key::KEY_F), t('f', 'F')),
        (k(Key::KEY_G), t('g', 'G')),
        (k(Key::KEY_H), t('h', 'H')),
        (k(Key::KEY_J), t('j', 'J')),
        (k(Key::KEY_K), t('k', 'K')),
        (k(Key::KEY_L), t('l', 'L')),
        (k(Key::KEY_SEMICOLON), t(';', ':')),
        (k(Key::KEY_APOSTROPHE), t('\'', '"')),
        (k(Key::KEY_Z), t('z', 'Z')),
        (k(Key::KEY_X), t('x', 'X')),
        (k(Key::KEY_C), t('c', 'C')),
        (k(Key::KEY_V), t('v', 'V')),
        (k(Key::KEY_B), t('b', 'B')),
        (k(Key::KEY_N), t('n', 'N')),
        (k(Key::KEY_M), t('m', 'M')),
        (k(Key::KEY_COMMA), t(',', '<')),
        (k(Key::KEY_DOT), t('.', '>')),
        (k(Key::KEY_SLASH), t('/', '?')),
        (k(Key::KEY_SPACE), t(' ', ' ')),
        (k(Key::KEY_KPASTERISK), t('*', '*')),
        (k(Key::KEY_KPPLUS), t('+', '+')),
        (k(Key::KEY_KPMINUS), t('-', '-')),
        (k(Key::KEY_KPDOT), t('.', '.')),
        (k(Key::KEY_KPSLASH), t('/', '/')),
        (k(Key::KEY_KPEQUAL), t('=', '=')),
        (k(Key::KEY_KPCOMMA), t(',', ',')),
        (k(Key::KEY_KP0), t('0', '0')),
        (k(Key::KEY_KP1), t('1', '1')),
        (k(Key::KEY_KP2), t('2', '2')),
        (k(Key::KEY_KP3), t('3', '3')),
        (k(Key::KEY_KP4), t('4', '4')),
        (k(Key::KEY_KP5), t('5', '5')),
        (k(Key::KEY_KP6), t('6', '6')),
        (k(Key::KEY_KP7), t('7', '7')),
        (k(Key::KEY_KP8), t('8', '8')),
        (k(Key::KEY_KP9), t('9', '9')),
    ];
    table
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, i)| KeyChar {
            base: i.base,
            shift: i.shift,
        })
}

fn special_seq(ev: &RawKey) -> Option<Vec<u8>> {
    let m = ev.mods;
    let mcode = m.mask();
    let seq = |s: &str| Some(s.as_bytes().to_vec());
    let modseq = |prefix: &str, fin: char| -> Option<Vec<u8>> {
        if mcode > 1 {
            Some(format!("\x1b[{};{}{}", prefix, mcode, fin).into_bytes())
        } else {
            None
        }
    };

    // plain sequences when no meaningful modifiers
    if mcode == 1 || mcode == 2 {
        let shift_only = mcode == 2;
        return match ev.code {
            c if c == Key::KEY_ENTER.code() || c == Key::KEY_KPENTER.code() => seq("\r"),
            c if c == Key::KEY_TAB.code() => {
                if shift_only {
                    seq("\x1b[Z")
                } else {
                    seq("\t")
                }
            }
            c if c == Key::KEY_BACKSPACE.code() => seq("\x7f"),
            c if c == Key::KEY_UP.code() => seq("\x1b[A"),
            c if c == Key::KEY_DOWN.code() => seq("\x1b[B"),
            c if c == Key::KEY_RIGHT.code() => seq("\x1b[C"),
            c if c == Key::KEY_LEFT.code() => seq("\x1b[D"),
            c if c == Key::KEY_HOME.code() => seq("\x1b[H"),
            c if c == Key::KEY_END.code() => seq("\x1b[F"),
            c if c == Key::KEY_PAGEUP.code() => seq("\x1b[5~"),
            c if c == Key::KEY_PAGEDOWN.code() => seq("\x1b[6~"),
            c if c == Key::KEY_INSERT.code() => seq("\x1b[2~"),
            c if c == Key::KEY_DELETE.code() => seq("\x1b[3~"),
            c if c == Key::KEY_F1.code() => seq("\x1bOP"),
            c if c == Key::KEY_F2.code() => seq("\x1bOQ"),
            c if c == Key::KEY_F3.code() => seq("\x1bOR"),
            c if c == Key::KEY_F4.code() => seq("\x1bOS"),
            c if c == Key::KEY_F5.code() => seq("\x1b[15~"),
            c if c == Key::KEY_F6.code() => seq("\x1b[17~"),
            c if c == Key::KEY_F7.code() => seq("\x1b[18~"),
            c if c == Key::KEY_F8.code() => seq("\x1b[19~"),
            c if c == Key::KEY_F9.code() => seq("\x1b[20~"),
            c if c == Key::KEY_F10.code() => seq("\x1b[21~"),
            c if c == Key::KEY_F11.code() => seq("\x1b[23~"),
            c if c == Key::KEY_F12.code() => seq("\x1b[24~"),
            _ => None,
        };
    }

    // with modifiers: xterm-style 1;<m><final> sequences
    match ev.code {
        c if c == Key::KEY_UP.code() => modseq("1", 'A'),
        c if c == Key::KEY_DOWN.code() => modseq("1", 'B'),
        c if c == Key::KEY_RIGHT.code() => modseq("1", 'C'),
        c if c == Key::KEY_LEFT.code() => modseq("1", 'D'),
        c if c == Key::KEY_HOME.code() => modseq("1", 'H'),
        c if c == Key::KEY_END.code() => modseq("1", 'F'),
        c if c == Key::KEY_PAGEUP.code() => modseq("5", '~'),
        c if c == Key::KEY_PAGEDOWN.code() => modseq("6", '~'),
        c if c == Key::KEY_INSERT.code() => modseq("2", '~'),
        c if c == Key::KEY_DELETE.code() => modseq("3", '~'),
        c if c == Key::KEY_ENTER.code() => Some(vec![b'\r']),
        c if c == Key::KEY_BACKSPACE.code() => Some(vec![b'\x08']),
        c if c == Key::KEY_TAB.code() => Some(vec![b'\t']),
        c if c == Key::KEY_ESC.code() => Some(vec![b'\x1b']),
        _ => None,
    }
}

/// Named key table for config binds: name -> keycode.
pub fn keyname_to_code(name: &str) -> Option<u16> {
    let n = name.to_ascii_lowercase();
    let k = |kk: Key| kk.code();
    if n.len() == 1 {
        let c = n.chars().next().unwrap();
        if c.is_ascii_digit() {
            let key = match c {
                '1' => Key::KEY_1,
                '2' => Key::KEY_2,
                '3' => Key::KEY_3,
                '4' => Key::KEY_4,
                '5' => Key::KEY_5,
                '6' => Key::KEY_6,
                '7' => Key::KEY_7,
                '8' => Key::KEY_8,
                '9' => Key::KEY_9,
                _ => Key::KEY_0,
            };
            return Some(k(key));
        }
        if c.is_ascii_alphabetic() {
            let key = match c {
                'q' => Key::KEY_Q,
                'w' => Key::KEY_W,
                'e' => Key::KEY_E,
                'r' => Key::KEY_R,
                't' => Key::KEY_T,
                'y' => Key::KEY_Y,
                'u' => Key::KEY_U,
                'i' => Key::KEY_I,
                'o' => Key::KEY_O,
                'p' => Key::KEY_P,
                'a' => Key::KEY_A,
                's' => Key::KEY_S,
                'd' => Key::KEY_D,
                'f' => Key::KEY_F,
                'g' => Key::KEY_G,
                'h' => Key::KEY_H,
                'j' => Key::KEY_J,
                'k' => Key::KEY_K,
                'l' => Key::KEY_L,
                'z' => Key::KEY_Z,
                'x' => Key::KEY_X,
                'c' => Key::KEY_C,
                'v' => Key::KEY_V,
                'b' => Key::KEY_B,
                'n' => Key::KEY_N,
                'm' => Key::KEY_M,
                _ => return None,
            };
            return Some(k(key));
        }
    }
    let map: &[(&str, Key)] = &[
        ("return", Key::KEY_ENTER),
        ("enter", Key::KEY_ENTER),
        ("esc", Key::KEY_ESC),
        ("escape", Key::KEY_ESC),
        ("tab", Key::KEY_TAB),
        ("space", Key::KEY_SPACE),
        ("backspace", Key::KEY_BACKSPACE),
        ("delete", Key::KEY_DELETE),
        ("del", Key::KEY_DELETE),
        ("insert", Key::KEY_INSERT),
        ("ins", Key::KEY_INSERT),
        ("home", Key::KEY_HOME),
        ("end", Key::KEY_END),
        ("pageup", Key::KEY_PAGEUP),
        ("pgup", Key::KEY_PAGEUP),
        ("pagedown", Key::KEY_PAGEDOWN),
        ("pgdn", Key::KEY_PAGEDOWN),
        ("up", Key::KEY_UP),
        ("down", Key::KEY_DOWN),
        ("left", Key::KEY_LEFT),
        ("right", Key::KEY_RIGHT),
        ("f1", Key::KEY_F1),
        ("f2", Key::KEY_F2),
        ("f3", Key::KEY_F3),
        ("f4", Key::KEY_F4),
        ("f5", Key::KEY_F5),
        ("f6", Key::KEY_F6),
        ("f7", Key::KEY_F7),
        ("f8", Key::KEY_F8),
        ("f9", Key::KEY_F9),
        ("f10", Key::KEY_F10),
        ("f11", Key::KEY_F11),
        ("f12", Key::KEY_F12),
        ("minus", Key::KEY_MINUS),
        ("equal", Key::KEY_EQUAL),
        ("grave", Key::KEY_GRAVE),
        ("bracketleft", Key::KEY_LEFTBRACE),
        ("bracketright", Key::KEY_RIGHTBRACE),
        ("backslash", Key::KEY_BACKSLASH),
        ("semicolon", Key::KEY_SEMICOLON),
        ("apostrophe", Key::KEY_APOSTROPHE),
        ("comma", Key::KEY_COMMA),
        ("dot", Key::KEY_DOT),
        ("period", Key::KEY_DOT),
        ("slash", Key::KEY_SLASH),
        ("kpenter", Key::KEY_KPENTER),
        ("kpplus", Key::KEY_KPPLUS),
        ("kpminus", Key::KEY_KPMINUS),
        ("kpasterisk", Key::KEY_KPASTERISK),
        ("kpslash", Key::KEY_KPSLASH),
        ("kpdot", Key::KEY_KPDOT),
        ("print", Key::KEY_PRINT),
        ("sysrq", Key::KEY_SYSRQ),
    ];
    map.iter()
        .find(|(name, _)| *name == n)
        .map(|(_, kk)| kk.code())
}

/// Parsed bind: modifier mask + keycode.
pub struct ParsedBind {
    pub mods: u8,
    pub code: u16,
}

pub fn parse_bind(key: &str) -> Option<ParsedBind> {
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut meta = false;
    let mut last: Option<String> = None;
    for part in key.split('+') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let lower = p.to_ascii_lowercase();
        match lower.as_str() {
            "ctrl" | "control" => ctrl = true,
            "alt" | "option" => alt = true,
            "shift" => shift = true,
            "super" | "meta" | "win" => meta = true,
            _ => last = Some(lower),
        }
    }
    let code = keyname_to_code(&last?)?;
    let mut mods = 0u8;
    if shift {
        mods |= 1;
    }
    if alt {
        mods |= 2;
    }
    if ctrl {
        mods |= 4;
    }
    if meta {
        mods |= 8;
    }
    Some(ParsedBind { mods, code })
}

/// Compiled bind list for fast matching.
pub struct BindTable {
    map: HashMap<(u16, u8), usize>, // (code, mods) -> index into binds
}

impl BindTable {
    pub fn build(binds: &[crate::config::Bind]) -> BindTable {
        let mut map = HashMap::new();
        for (i, b) in binds.iter().enumerate() {
            if let Some(p) = parse_bind(&b.key) {
                map.insert((p.code, p.mods), i);
            } else if !b.key.is_empty() {
                eprintln!("lft: unknown key name in bind: {}", b.key);
            }
        }
        BindTable { map }
    }

    pub fn match_key(&self, ev: &RawKey) -> Option<usize> {
        if ev.value == 0 {
            return None;
        }
        let mods = ev.mods.mask();
        self.map.get(&(ev.code, mods)).copied()
    }
}
