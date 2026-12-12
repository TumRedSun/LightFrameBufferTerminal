// SPDX-License-Identifier: GPL-3.0-only
//! Screencast server: JPEG frames of every monitor + raw PCM audio over TCP.
//!
//! Designed for a future TUI discord client (or any external tool): the
//! composited monitor buffers are already here, so streaming costs one JPEG
//! encode per monitor per frame tick plus a raw PCM pipe from pipewire.
//!
//! Wire format (all integers little-endian):
//! ```text
//! header:
//!   10 bytes  magic "LFTSTREAM1"
//!    1 byte   flags (bit0 = audio stream follows)
//!    1 byte   monitor count
//!    4 bytes  fps
//!    2 bytes  reserved
//!   per monitor: 4 bytes width, 4 bytes height
//!   audio block: 4 bytes sample_rate, 2 bytes channels, 2 bytes bits
//! packets:
//!    1 byte   type ('V' video JPEG / 'A' audio PCM)
//!    1 byte   monitor index
//!    2 bytes  sequence
//!    4 bytes  payload length
//!    payload  JPEG (RGB8) or PCM s16le 48 kHz stereo
//! ```

use crate::config::StreamSection;
use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

type Slot<T> = Arc<Mutex<Option<T>>>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn broadcast(clients: &Mutex<Vec<TcpStream>>, pkt: &[u8]) {
    let mut list = lock(clients);
    let mut dead: Vec<usize> = Vec::new();
    for (i, c) in list.iter_mut().enumerate() {
        if c.write_all(pkt).is_err() {
            dead.push(i);
        }
    }
    for i in dead.into_iter().rev() {
        list.remove(i);
    }
}

pub struct Streamer {
    /// Latest monitor buffer per monitor; the main loop pushes, the encoder
    /// takes (frame skipping is free).
    slots: Vec<Slot<Vec<u32>>>,
    stop: Arc<AtomicBool>,
}

impl Streamer {
    /// Start the server; returns None if the port is disabled or busy.
    pub fn start(cfg: &StreamSection, dims: &[(usize, usize)]) -> Option<Streamer> {
        if cfg.port == 0 || dims.is_empty() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let clients: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
        let slots: Vec<Slot<Vec<u32>>> =
            dims.iter().map(|_| Arc::new(Mutex::new(None))).collect();
        let last_jpeg: Vec<Slot<Vec<u8>>> =
            dims.iter().map(|_| Arc::new(Mutex::new(None))).collect();
        let audio_on = cfg.audio && !cfg.audio_cmd_eff().is_empty();
        let fps = cfg.fps_eff();

        // ---- header ----
        let mut header = Vec::with_capacity(18 + dims.len() * 8 + 8);
        header.extend_from_slice(b"LFTSTREAM1");
        header.push(if audio_on { 1 } else { 0 });
        header.push(dims.len() as u8);
        header.extend_from_slice(&fps.to_le_bytes());
        header.extend_from_slice(&0u16.to_le_bytes());
        for &(w, h) in dims {
            header.extend_from_slice(&(w as u32).to_le_bytes());
            header.extend_from_slice(&(h as u32).to_le_bytes());
        }
        header.extend_from_slice(&48000u32.to_le_bytes()); // sample rate
        header.extend_from_slice(&2u16.to_le_bytes()); // channels
        header.extend_from_slice(&16u16.to_le_bytes()); // bits

        // ---- acceptor: hand out header, register client ----
        let addr = cfg.listen_addr();
        let listener = match std::net::TcpListener::bind(&addr) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("lft: stream: bind {addr}: {e}");
                return None;
            }
        };
        listener
            .set_nonblocking(true)
            .ok();
        eprintln!(
            "lft: stream server on {addr}: {} monitor(s), {} fps, audio={}",
            dims.len(),
            fps,
            audio_on
        );
        {
            let stop2 = stop.clone();
            let clients2 = clients.clone();
            let header = Arc::new(header);
            thread::spawn(move || {
                while !stop2.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut s, _)) => {
                            let _ = s.set_nodelay(true);
                            if s.write_all(&header).is_ok() {
                                lock(&clients2).push(s);
                            }
                        }
                        Err(_) => thread::sleep(Duration::from_millis(100)),
                    }
                }
            });
        }

        // ---- video encoder: JPEG per monitor per tick ----
        {
            let stop2 = stop.clone();
            let clients2 = clients.clone();
            let slots2 = slots.clone();
            let last2 = last_jpeg.clone();
            let q = cfg.quality_eff() as u8;
            let dims = dims.to_vec();
            thread::spawn(move || {
                let interval = Duration::from_millis(1000 / u64::from(fps.max(1)));
                let mut seq: u16 = 0;
                loop {
                    if stop2.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(interval);
                    for (mi, &(w, h)) in dims.iter().enumerate() {
                        let buf = lock(&slots2[mi]).take();
                        if let Some(buf) = buf {
                            let mut rgb = Vec::with_capacity(w * h * 3);
                            for &p in &buf {
                                rgb.push(((p >> 16) & 0xff) as u8);
                                rgb.push(((p >> 8) & 0xff) as u8);
                                rgb.push((p & 0xff) as u8);
                            }
                            let mut jpg = Vec::new();
                            let mut enc = JpegEncoder::new_with_quality(&mut jpg, q);
                            if enc
                                .encode(&rgb, w as u32, h as u32, ExtendedColorType::Rgb8)
                                .is_ok()
                            {
                                *lock(&last2[mi]) = Some(jpg);
                            }
                        }
                        if let Some(jpg) = lock(&last2[mi]).clone() {
                            let mut pkt = Vec::with_capacity(8 + jpg.len());
                            pkt.push(b'V');
                            pkt.push(mi as u8);
                            pkt.extend_from_slice(&seq.to_le_bytes());
                            pkt.extend_from_slice(&(jpg.len() as u32).to_le_bytes());
                            pkt.extend_from_slice(&jpg);
                            seq = seq.wrapping_add(1);
                            broadcast(&clients2, &pkt);
                        }
                    }
                }
            });
        }

        // ---- audio: raw PCM from a pipewire recorder (or any command) ----
        if audio_on {
            let stop2 = stop.clone();
            let clients2 = clients.clone();
            let cmd = cfg.audio_cmd_eff();
            thread::spawn(move || {
                let mut seq: u16 = 0;
                loop {
                    if stop2.load(Ordering::Relaxed) {
                        break;
                    }
                    let mut child = match Command::new("sh")
                        .args(["-c", &cmd])
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                    {
                        Ok(c) => c,
                        Err(e) => {
                            eprintln!("lft: stream audio: spawn sh -c '{cmd}': {e}");
                            break;
                        }
                    };
                    if let Some(mut out) = child.stdout.take() {
                        let mut chunk = vec![0u8; 4800]; // ~25 ms of s16le 48k stereo
                        loop {
                            if stop2.load(Ordering::Relaxed) {
                                break;
                            }
                            match out.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    let mut pkt = Vec::with_capacity(8 + n);
                                    pkt.push(b'A');
                                    pkt.push(0);
                                    pkt.extend_from_slice(&seq.to_le_bytes());
                                    pkt.extend_from_slice(&(n as u32).to_le_bytes());
                                    pkt.extend_from_slice(&chunk[..n]);
                                    seq = seq.wrapping_add(1);
                                    broadcast(&clients2, &pkt);
                                }
                            }
                        }
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    if stop2.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(1000)); // recorder died: respawn
                }
            });
        }

        Some(Streamer { slots, stop })
    }

    /// Hand the composited buffer of monitor `mon` to the encoder thread.
    pub fn publish(&self, mon: usize, buf: &[u32]) {
        if let Some(slot) = self.slots.get(mon) {
            *lock(slot) = Some(buf.to_vec());
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for Streamer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
