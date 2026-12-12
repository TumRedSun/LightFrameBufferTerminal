// SPDX-License-Identifier: GPL-3.0-only
//! System clipboard for lft + a tiny IPC so any program on the machine can
//! use it ("the clipboard must be compatible with programs").
//!
//! One global clipboard holds text, file references or a PNG image.  A unix
//! socket exposes it to the rest of the system, and the `lft clip`
//! subcommand is a ready-made client (children of lft inherit
//! LFT_CLIP_SOCKET, so apps inside the terminal can just run `lft clip`):
//!
//! ```text
//! lft clip copy "hello"          set text
//! lft clip copyfile shot.png     set file reference (paste = path)
//! lft clip copyimage shot.png    set raw PNG image
//! lft clip paste                 print contents (text / paths / raw PNG)
//! ```
//!
//! Wire protocol (unix socket, LF-terminated request lines):
//! ```text
//! ping                -> pong
//! copy <base64>       -> ok          (utf-8 text payload)
//! copyfile <path>     -> ok
//! copyimage <len>\n   -> ok          (<len> raw PNG bytes follow)
//! paste               -> text <len>\n<bytes>
//!                        files <n>\n<path>\n...
//!                        image <len>\n<png bytes>
//!                        empty
//! ```
//!
//! Apps running inside the terminal can also set the clipboard the standard
//! way: OSC 52 (ps = "52") is handled by the terminal emulator itself.

use base64::Engine;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq)]
pub enum Clip {
    Empty,
    Text(String),
    Files(Vec<String>),
    /// Raw PNG bytes.
    Image(Vec<u8>),
}

static CLIP: Mutex<Option<Clip>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<Clip>> {
    CLIP.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn set(c: Clip) {
    *lock() = Some(c);
}

pub fn get() -> Clip {
    lock().clone().unwrap_or(Clip::Empty)
}

pub fn set_text(t: String) {
    if !t.is_empty() {
        set(Clip::Text(t));
    }
}

pub fn set_files(v: Vec<String>) {
    if !v.is_empty() {
        set(Clip::Files(v));
    }
}

pub fn set_image(png: Vec<u8>) {
    if !png.is_empty() {
        set(Clip::Image(png));
    }
}

pub fn socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("LFT_CLIP_SOCKET") {
        return PathBuf::from(p);
    }
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(dir).join("lft-clipboard.sock")
}

static CLIP_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Start the clipboard IPC server on a background thread.
pub fn serve() {
    let path = socket_path();
    if path.as_os_str().is_empty() {
        return;
    }
    let _ = std::fs::remove_file(&path);
    let Ok(listener) = UnixListener::bind(&path) else {
        eprintln!("lft: clipboard: cannot bind {}", path.display());
        return;
    };
    *CLIP_PATH.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.clone());
    eprintln!("lft: clipboard socket {}", path.display());
    std::thread::Builder::new()
        .name("clip-ipc".into())
        .spawn(move || {
            for stream in listener.incoming() {
                if let Ok(s) = stream {
                    let _ = handle(s);
                }
            }
        })
        .ok();
}

/// Remove the clipboard socket (called when the compositor exits).
pub fn cleanup() {
    if let Some(p) = CLIP_PATH.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = std::fs::remove_file(&p);
    }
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

fn handle(mut s: UnixStream) -> std::io::Result<()> {
    let req = read_line(&mut s, 1 << 20)?;
    let (cmd, arg) = req.split_once(' ').unwrap_or((&req, ""));
    match cmd {
        "ping" => s.write_all(b"pong\n")?,
        "copy" => {
            let text = base64::engine::general_purpose::STANDARD
                .decode(arg.trim())
                .ok()
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            set_text(text);
            s.write_all(b"ok\n")?;
        }
        "copyfile" => {
            if arg.trim().is_empty() {
                s.write_all(b"err no path\n")?;
            } else {
                set_files(vec![arg.trim().to_string()]);
                s.write_all(b"ok\n")?;
            }
        }
        "copyimage" => {
            let n: usize = arg.trim().parse().unwrap_or(0);
            if n == 0 || n > 64 * 1024 * 1024 {
                s.write_all(b"err bad size\n")?;
            } else {
                let mut png = vec![0u8; n];
                s.read_exact(&mut png)?;
                set_image(png);
                s.write_all(b"ok\n")?;
            }
        }
        "paste" => match get() {
            Clip::Text(t) => {
                s.write_all(format!("text {}\n", t.len()).as_bytes())?;
                s.write_all(t.as_bytes())?;
            }
            Clip::Files(v) => {
                s.write_all(format!("files {}\n", v.len()).as_bytes())?;
                for f in &v {
                    s.write_all(format!("{f}\n").as_bytes())?;
                }
            }
            Clip::Image(png) => {
                s.write_all(format!("image {}\n", png.len()).as_bytes())?;
                s.write_all(&png)?;
            }
            Clip::Empty => s.write_all(b"empty\n")?,
        },
        _ => s.write_all(b"err unknown\n")?,
    }
    let _ = s.flush();
    Ok(())
}

// ---------------------------------------------------------------------
// CLI client (`lft clip ...`)
// ---------------------------------------------------------------------

pub fn client_main(argv: &[String]) -> i32 {
    let Some(cmd) = argv.first() else {
        eprintln!("usage: lft clip copy TEXT | copyfile PATH | copyimage PATH | paste");
        return 2;
    };
    let mut s = match UnixStream::connect(socket_path()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "lft clip: cannot reach clipboard socket {}: {e} (is lft running?)",
                socket_path().display()
            );
            return 1;
        }
    };
    match cmd.as_str() {
        "copy" => {
            let text = argv[1..].join(" ");
            if text.is_empty() {
                eprintln!("lft clip copy: empty text");
                return 2;
            }
            let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
            if writeln!(s, "copy {b64}").is_err() || !expect_ok(&mut s) {
                return 1;
            }
        }
        "copyfile" => {
            let Some(path) = argv.get(1) else {
                eprintln!("usage: lft clip copyfile PATH");
                return 2;
            };
            let abs = std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
            if writeln!(s, "copyfile {}", abs.display()).is_err() || !expect_ok(&mut s) {
                return 1;
            }
        }
        "copyimage" => {
            let Some(path) = argv.get(1) else {
                eprintln!("usage: lft clip copyimage PATH");
                return 2;
            };
            let png = match std::fs::read(path) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("lft clip copyimage {path}: {e}");
                    return 1;
                }
            };
            if write!(s, "copyimage {}\n", png.len()).is_err() {
                return 1;
            }
            if s.write_all(&png).is_err() || !expect_ok(&mut s) {
                return 1;
            }
        }
        "paste" => {
            if writeln!(s, "paste").is_err() {
                return 1;
            }
            let reply = match read_line(&mut s, 4096) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("lft clip paste: {e}");
                    return 1;
                }
            };
            let (kind, arg) = reply.split_once(' ').unwrap_or((&reply, ""));
            match kind {
                "text" => {
                    let n: usize = arg.parse().unwrap_or(0);
                    let mut buf = vec![0u8; n];
                    if s.read_exact(&mut buf).is_err() {
                        return 1;
                    }
                    let _ = std::io::stdout().write_all(&buf);
                }
                "files" => {
                    let n: usize = arg.parse().unwrap_or(0);
                    for _ in 0..n {
                        match read_line(&mut s, 1 << 16) {
                            Ok(p) => println!("{p}"),
                            Err(_) => break,
                        }
                    }
                }
                "image" => {
                    let n: usize = arg.parse().unwrap_or(0);
                    let mut buf = vec![0u8; n];
                    if s.read_exact(&mut buf).is_err() {
                        return 1;
                    }
                    let _ = std::io::stdout().write_all(&buf);
                }
                "empty" => eprintln!("lft clip: clipboard is empty"),
                other => eprintln!("lft clip: unexpected reply: {other}"),
            }
        }
        other => {
            eprintln!("lft clip: unknown command '{other}'");
            return 2;
        }
    }
    0
}

fn expect_ok(s: &mut UnixStream) -> bool {
    match read_line(s, 4096) {
        Ok(r) if r.starts_with("ok") => true,
        Ok(r) => {
            eprintln!("lft clip: {r}");
            false
        }
        Err(e) => {
            eprintln!("lft clip: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_roundtrip() {
        set_text("hello".into());
        assert_eq!(get(), Clip::Text("hello".into()));
        set_image(vec![1, 2, 3]);
        assert_eq!(get(), Clip::Image(vec![1, 2, 3]));
        set_files(vec!["/tmp/a.png".into()]);
        assert_eq!(get(), Clip::Files(vec!["/tmp/a.png".into()]));
        *lock() = None;
    }
}
