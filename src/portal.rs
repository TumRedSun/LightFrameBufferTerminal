// SPDX-License-Identifier: GPL-3.0-only
//! Minimal xdg-desktop-portal replacement, demo-oriented.
//!
//! Any program asks the unix socket for a screenshot or a screencast; lft
//! pops up an in-compositor chooser (monitors or visible windows); only the
//! picked source is handed to the requester.  Audio is always transmitted
//! alongside video (raw PCM s16le 48 kHz stereo captured via PipeWire).
//!
//! Socket: `$LFT_PORTAL_SOCKET` or `$XDG_RUNTIME_DIR/lft-portal.sock`.
//!
//! Request protocol (LF-terminated lines):
//! ```text
//! ping         -> pong
//! screenshot   -> ok <w> <h> <nbytes>\n  followed by <nbytes> raw RGB8
//!              -> err cancelled          (user closed the chooser)
//! stream       -> ok\n then the LFTSTREAM2 binary protocol below
//! ```
//!
//! LFTSTREAM2 (all integers little-endian):
//! ```text
//! header (28 bytes):
//!   10 bytes  magic "LFTSTREAM2"
//!    1 byte   kind: 'M' monitor / 'W' window
//!    4 bytes  width
//!    4 bytes  height
//!    1 byte   audio flag (1 = audio packets follow)
//!    4 bytes  sample rate (48000)
//!    2 bytes  channels (2)
//!    2 bytes  bits (16)
//! packets:
//!    1 byte   type ('V' JPEG video / 'A' PCM audio)
//!    1 byte   reserved
//!    2 bytes  sequence
//!    4 bytes  payload length
//!    payload  JPEG (RGB8) or PCM s16le
//! ```
//!
//! Ready-made CLI clients (also used for testing):
//! ```text
//! lft portal screenshot [out.png]        wait for chooser, save PNG
//! lft portal stream [seconds] [outdir]   save JPEG frames + audio.pcm
//! ```

use crate::config::PortalSection;
use crate::layout::Rect;
use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MAGIC: &[u8; 10] = b"LFTSTREAM2";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ReqKind {
    Screenshot,
    Stream,
}

pub struct PortalReq {
    pub kind: ReqKind,
    pub client: UnixStream,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Source {
    Monitor(usize),
    Pane(u32), // pane id
}

struct Session {
    id: u64,
    source: Source,
    slot: Arc<Mutex<Option<(usize, usize, Vec<u32>)>>>, // w, h, xrgb
    alive: Arc<AtomicBool>,
}

pub struct Portal {
    queue: Arc<Mutex<Vec<PortalReq>>>,
    sessions: Arc<Mutex<Vec<Session>>>,
    next_id: AtomicU64,
    audio: bool,
    audio_cmd: String,
    fps: u32,
    path: PathBuf,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn socket_path(custom: &str) -> PathBuf {
    if !custom.is_empty() {
        return PathBuf::from(custom);
    }
    if let Ok(p) = std::env::var("LFT_PORTAL_SOCKET") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(dir).join("lft-portal.sock")
}

impl Portal {
    /// Start the socket server. `wake` is called when a request is queued so
    /// the main loop can wake up and show the chooser.
    pub fn start(cfg: &PortalSection, audio_cmd: &str, wake_fd: i32) -> Option<Portal> {
        let path = socket_path(&cfg.socket);
        let _ = std::fs::remove_file(&path);
        let listener = match UnixListener::bind(&path) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("lft: portal: bind {}: {e}", path.display());
                return None;
            }
        };
        eprintln!("lft: portal socket {}", path.display());

        // audio is always offered: only claim it if the recorder exists
        let first = audio_cmd.split_whitespace().next().unwrap_or("").to_string();
        let audio = cfg.audio
            && !first.is_empty()
            && Command::new("sh")
                .args(["-c", &format!("command -v {first} >/dev/null 2>&1")])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        if !audio {
            eprintln!("lft: portal: audio recorder '{first}' not found, streams will be video-only");
        }

        let queue: Arc<Mutex<Vec<PortalReq>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let queue = queue.clone();
            thread::Builder::new()
                .name("portal-accept".into())
                .spawn(move || {
                    for stream in listener.incoming() {
                        let Ok(mut s) = stream else { continue };
                        // read one request line
                        let mut line = Vec::new();
                        let mut b = [0u8; 1];
                        loop {
                            match s.read(&mut b) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    if b[0] == b'\n' {
                                        break;
                                    }
                                    line.push(b[0]);
                                    if line.len() > 64 {
                                        break;
                                    }
                                }
                            }
                        }
                        let kind = match line.as_slice() {
                            b"screenshot" => ReqKind::Screenshot,
                            b"stream" => ReqKind::Stream,
                            b"ping" => {
                                let _ = s.write_all(b"pong lft-portal\n");
                                continue;
                            }
                            _ => {
                                let _ = s.write_all(b"err unknown request\n");
                                continue;
                            }
                        };
                        lock(&queue).push(PortalReq { kind, client: s });
                        let one: u64 = 1;
                        unsafe {
                            libc::write(wake_fd, &one as *const u64 as *const libc::c_void, 8);
                        }
                    }
                })
                .ok();
        }

        Some(Portal {
            queue,
            sessions: Arc::new(Mutex::new(Vec::new())),
            next_id: AtomicU64::new(1),
            audio,
            audio_cmd: audio_cmd.to_string(),
            fps: cfg.fps_eff(),
            path,
        })
    }

    /// Pop one pending portal request (the chooser shows one at a time).
    pub fn take_request(&self) -> Option<PortalReq> {
        let mut q = lock(&self.queue);
        if q.is_empty() {
            None
        } else {
            Some(q.remove(0))
        }
    }

    /// Reply to a screenshot request with raw RGB8 bytes.
    pub fn answer_screenshot(&self, client: UnixStream, rgb: &[u8], w: usize, h: usize) {
        let mut s = client;
        let _ = s.write_all(format!("ok {w} {h} {}\n", rgb.len()).as_bytes());
        let _ = s.write_all(rgb);
        let _ = s.flush();
    }

    /// The user closed the chooser without picking anything.
    pub fn answer_cancel(&self, client: UnixStream) {
        let mut s = client;
        let _ = s.write_all(b"err cancelled\n");
        let _ = s.flush();
    }

    /// Start streaming the chosen source to the requester.  Audio is always
    /// transmitted when a recorder is available.
    pub fn start_stream(&self, client: UnixStream, source: Source, dims: (usize, usize)) {
        let (w, h) = dims;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let alive = Arc::new(AtomicBool::new(true));
        let slot: Arc<Mutex<Option<(usize, usize, Vec<u32>)>>> = Arc::new(Mutex::new(None));
        let mut s = client;
        let kind = match source {
            Source::Monitor(_) => b'M',
            Source::Pane(_) => b'W',
        };
        let mut header = Vec::with_capacity(28);
        if s.write_all(b"ok\n").is_err() {
            return;
        }
        header.extend_from_slice(MAGIC);
        header.push(kind);
        header.extend_from_slice(&(w as u32).to_le_bytes());
        header.extend_from_slice(&(h as u32).to_le_bytes());
        header.push(if self.audio { 1 } else { 0 });
        header.extend_from_slice(&48000u32.to_le_bytes());
        header.extend_from_slice(&2u16.to_le_bytes());
        header.extend_from_slice(&16u16.to_le_bytes());
        if s.write_all(&header).is_err() {
            return;
        }

        // video encoder thread
        {
            let s = s.try_clone().expect("portal: dup client socket");
            let slot2 = slot.clone();
            let alive2 = alive.clone();
            let fps = self.fps;
            thread::Builder::new()
                .name(format!("portal-v{id}"))
                .spawn(move || {
                    let mut out = s;
                    let interval = Duration::from_millis(1000 / u64::from(fps.max(1)));
                    let mut seq: u16 = 0;
                    loop {
                        if !alive2.load(Ordering::Relaxed) {
                            break;
                        }
                        thread::sleep(interval);
                        let frame = lock(&slot2).take();
                        let Some((w, h, buf)) = frame else { continue };
                        let mut rgb = Vec::with_capacity(w * h * 3);
                        for &p in &buf {
                            rgb.push(((p >> 16) & 0xff) as u8);
                            rgb.push(((p >> 8) & 0xff) as u8);
                            rgb.push((p & 0xff) as u8);
                        }
                        let mut jpg = Vec::new();
                        let mut enc = JpegEncoder::new_with_quality(&mut jpg, 80);
                        if enc
                            .encode(&rgb, w as u32, h as u32, ExtendedColorType::Rgb8)
                            .is_err()
                        {
                            continue;
                        }
                        let mut pkt = Vec::with_capacity(8 + jpg.len());
                        pkt.push(b'V');
                        pkt.push(0);
                        pkt.extend_from_slice(&seq.to_le_bytes());
                        pkt.extend_from_slice(&(jpg.len() as u32).to_le_bytes());
                        pkt.extend_from_slice(&jpg);
                        seq = seq.wrapping_add(1);
                        if out.write_all(&pkt).is_err() {
                            alive2.store(false, Ordering::Relaxed);
                            break;
                        }
                    }
                })
                .ok();
        }

        // audio thread: always transmitted alongside the chosen video source
        if self.audio {
            let alive2 = alive.clone();
            let cmd = self.audio_cmd.clone();
            thread::Builder::new()
                .name(format!("portal-a{id}"))
                .spawn(move || {
                    let mut out = s;
                    let mut seq: u16 = 0;
                    loop {
                        if !alive2.load(Ordering::Relaxed) {
                            break;
                        }
                        let mut child = match Command::new("sh")
                            .args(["-c", &cmd])
                            .stdout(Stdio::piped())
                            .stderr(Stdio::null())
                            .spawn()
                        {
                            Ok(c) => c,
                            Err(_) => break,
                        };
                        if let Some(mut pipe) = child.stdout.take() {
                            let mut chunk = vec![0u8; 4800]; // ~25 ms s16le 48k stereo
                            loop {
                                if !alive2.load(Ordering::Relaxed) {
                                    break;
                                }
                                match pipe.read(&mut chunk) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => {
                                        let mut pkt = Vec::with_capacity(8 + n);
                                        pkt.push(b'A');
                                        pkt.push(0);
                                        pkt.extend_from_slice(&seq.to_le_bytes());
                                        pkt.extend_from_slice(&(n as u32).to_le_bytes());
                                        pkt.extend_from_slice(&chunk[..n]);
                                        seq = seq.wrapping_add(1);
                                        if out.write_all(&pkt).is_err() {
                                            alive2.store(false, Ordering::Relaxed);
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        let _ = child.kill();
                        let _ = child.wait();
                        if !alive2.load(Ordering::Relaxed) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(1000));
                    }
                    alive2.store(false, Ordering::Relaxed);
                })
                .ok();
        }

        lock(&self.sessions).push(Session {
            id,
            source,
            slot,
            alive,
        });
    }

    /// Live sessions: (id, source).
    pub fn sources(&self) -> Vec<(u64, Source)> {
        let mut ss = lock(&self.sessions);
        ss.retain(|s| s.alive.load(Ordering::Relaxed));
        ss.iter().map(|s| (s.id, s.source)).collect()
    }

    /// Push a composited xrgb frame to a session.
    pub fn push_frame(&self, id: u64, buf: &[u32], w: usize) {
        let ss = lock(&self.sessions);
        if let Some(s) = ss.iter().find(|s| s.id == id) {
            let h = buf.len() / w.max(1);
            *lock(&s.slot) = Some((w, h, buf.to_vec()));
        }
    }

    pub fn drop_session(&self, id: u64) {
        let mut ss = lock(&self.sessions);
        if let Some(s) = ss.iter().find(|s| s.id == id) {
            s.alive.store(false, Ordering::Relaxed);
        }
        ss.retain(|s| s.alive.load(Ordering::Relaxed));
    }

    pub fn session_count(&self) -> usize {
        lock(&self.sessions).len()
    }
}

impl Drop for Portal {
    fn drop(&mut self) {
        for s in lock(&self.sessions).iter() {
            s.alive.store(false, Ordering::Relaxed);
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

// ---------------------------------------------------------------------
// helpers shared with main.rs
// ---------------------------------------------------------------------

/// Crop an xrgb buffer into (w, h, buffer).
pub fn crop_xrgb(buf: &[u32], buf_w: usize, rect: Rect) -> Vec<u32> {
    let mut out = Vec::with_capacity(rect.w * rect.h);
    for y in rect.y..(rect.y + rect.h).min(buf.len() / buf_w.max(1)) {
        let row = y * buf_w;
        out.extend_from_slice(&buf[row + rect.x..(row + rect.x + rect.w).min(row + buf_w)]);
    }
    out
}

/// Encode RGB8 bytes as PNG in memory.
pub fn encode_png(rgb: &[u8], w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let enc = image::codecs::png::PngEncoder::new(&mut out);
    let _ = image::ImageEncoder::write_image(enc, rgb, w, h, image::ExtendedColorType::Rgb8);
    out
}

// ---------------------------------------------------------------------
// CLI client (`lft portal ...`)
// ---------------------------------------------------------------------

fn connect_portal() -> std::io::Result<UnixStream> {
    let path = socket_path("");
    UnixStream::connect(path)
}

fn read_line(s: &mut UnixStream, cap: usize) -> std::io::Result<String> {
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    loop {
        let n = s.read(&mut b)?;
        if n == 0 {
            break;
        }
        if b[0] == b'\n' {
            break;
        }
        line.push(b[0]);
        if line.len() > cap {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

pub fn client_main(argv: &[String]) -> i32 {
    let Some(cmd) = argv.first() else {
        eprintln!("usage: lft portal screenshot [out.png] | stream [seconds] [outdir]");
        return 2;
    };
    let mut s = match connect_portal() {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "lft portal: cannot reach {} : {e} (is lft running?)",
                socket_path("").display()
            );
            return 1;
        }
    };
    match cmd.as_str() {
        "screenshot" => {
            let out = argv.get(1).cloned().unwrap_or_else(|| "portal-shot.png".into());
            if writeln!(s, "screenshot").is_err() {
                return 1;
            }
            eprintln!("lft portal: waiting for a source to be picked in the lft chooser…");
            let reply = read_line(&mut s, 4096).unwrap_or_default();
            let Some(rest) = reply.strip_prefix("ok ") else {
                eprintln!("lft portal: {reply}");
                return 1;
            };
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() != 3 {
                eprintln!("lft portal: bad reply '{reply}'");
                return 1;
            }
            let (w, h, n) = (
                parts[0].parse::<u32>().unwrap_or(0),
                parts[1].parse::<u32>().unwrap_or(0),
                parts[2].parse::<usize>().unwrap_or(0),
            );
            let mut rgb = vec![0u8; n];
            if s.read_exact(&mut rgb).is_err() {
                eprintln!("lft portal: short read");
                return 1;
            }
            match image::save_buffer(&out, &rgb, w, h, image::ColorType::Rgb8) {
                Ok(_) => {
                    println!("{out}");
                    0
                }
                Err(e) => {
                    eprintln!("lft portal: {out}: {e}");
                    1
                }
            }
        }
        "stream" => {
            let secs: u64 = argv.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);
            let outdir = argv.get(2).cloned().unwrap_or_else(|| ".".into());
            let _ = std::fs::create_dir_all(&outdir);
            if writeln!(s, "stream").is_err() {
                return 1;
            }
            eprintln!("lft portal: waiting for a source to be picked in the lft chooser…");
            let reply = read_line(&mut s, 4096).unwrap_or_default();
            if reply != "ok" {
                eprintln!("lft portal: {reply}");
                return 1;
            }
            let mut header = [0u8; 28];
            if s.read_exact(&mut header).is_err() || &header[..10] != MAGIC {
                eprintln!("lft portal: bad stream header");
                return 1;
            }
            let kind = header[10] as char;
            let w = u32::from_le_bytes(header[11..15].try_into().unwrap());
            let h = u32::from_le_bytes(header[15..19].try_into().unwrap());
            let audio = header[19] == 1;
            eprintln!("lft portal: streaming {kind} {w}x{h} audio={audio} for {secs}s -> {outdir}");
            let audio_path = PathBuf::from(&outdir).join("audio.pcm");
            let mut audio_out = if audio {
                std::fs::File::create(&audio_path).ok()
            } else {
                None
            };
            let deadline = Instant::now() + Duration::from_secs(secs);
            let mut frames = 0u64;
            let mut audio_bytes = 0u64;
            let mut pkt = [0u8; 8];
            while Instant::now() < deadline {
                if s.read_exact(&mut pkt).is_err() {
                    break;
                }
                let len = u32::from_le_bytes(pkt[4..8].try_into().unwrap()) as usize;
                let mut payload = vec![0u8; len];
                if s.read_exact(&mut payload).is_err() {
                    break;
                }
                match pkt[0] {
                    b'V' => {
                        let path = PathBuf::from(&outdir).join(format!("frame-{frames:05}.jpg"));
                        if std::fs::write(&path, &payload).is_ok() {
                            frames += 1;
                        }
                    }
                    b'A' => {
                        if let Some(f) = audio_out.as_mut() {
                            if f.write_all(&payload).is_ok() {
                                audio_bytes += len as u64;
                            }
                        }
                    }
                    _ => {}
                }
            }
            println!("{outdir}: {frames} frame(s), {audio_bytes} audio byte(s)");
            if frames == 0 {
                1
            } else {
                0
            }
        }
        other => {
            eprintln!("lft portal: unknown command '{other}'");
            2
        }
    }
}
