// SPDX-License-Identifier: GPL-3.0-only
//! Screen backends: the `Screen` trait plus the PNG (headless test) backend.
//! Real backends live in `fb.rs` (fbdev), `screen_drm.rs` (DRM/KMS, multi
//! monitor) — all of them present a full-frame XRGB `&[u32]`.

use crate::fb::FbScreen;
use std::path::PathBuf;

pub trait Screen: Send {
    fn width(&self) -> usize;
    fn height(&self) -> usize;
    /// Present a full-screen XRGB buffer (exactly width * height pixels).
    fn present(&mut self, buf: &[u32]);
    fn name(&self) -> String;
    /// Headless backends can save their last frame; default: nothing to save.
    fn save(&self) -> bool {
        false
    }
    /// Save the last frame to an arbitrary path (headless test harness).
    fn save_to(&self, _path: &str) {
        let _ = _path;
    }
}

impl Screen for FbScreen {
    fn width(&self) -> usize {
        self.width
    }
    fn height(&self) -> usize {
        self.height
    }
    fn present(&mut self, buf: &[u32]) {
        FbScreen::present(self, buf)
    }
    fn name(&self) -> String {
        "fbdev".into()
    }
}

/// Headless backend: keeps the last frame in RAM, saved as PNG on demand.
pub struct PngScreen {
    pub w: usize,
    pub h: usize,
    pub path: PathBuf,
    last: Vec<u32>,
    pub presents: u64,
}

impl PngScreen {
    pub fn new(w: usize, h: usize, path: PathBuf) -> PngScreen {
        PngScreen {
            w,
            h,
            path,
            last: vec![0; w * h],
            presents: 0,
        }
    }

    /// Write the last presented frame to disk (PNG).
    pub fn save_png(&self) -> std::io::Result<()> {
        let mut rgba = vec![0u8; self.w * self.h * 4];
        for (i, p) in self.last.iter().enumerate() {
            let p = *p;
            rgba[i * 4] = (p >> 16) as u8;
            rgba[i * 4 + 1] = (p >> 8) as u8;
            rgba[i * 4 + 2] = p as u8;
            rgba[i * 4 + 3] = 255;
        }
        let img = image::RgbaImage::from_raw(self.w as u32, self.h as u32, rgba).unwrap();
        let _ = img.save(&self.path);
        Ok(())
    }
}

impl Screen for PngScreen {
    fn width(&self) -> usize {
        self.w
    }
    fn height(&self) -> usize {
        self.h
    }
    fn present(&mut self, buf: &[u32]) {
        self.last.copy_from_slice(&buf[..self.w * self.h]);
        self.presents += 1;
    }
    fn name(&self) -> String {
        format!("png:{}", self.path.display())
    }
    fn save(&self) -> bool {
        self.save_png().is_ok()
    }
    fn save_to(&self, path: &str) {
        let mut rgba = vec![0u8; self.w * self.h * 4];
        for (i, p) in self.last.iter().enumerate() {
            let p = *p;
            rgba[i * 4] = (p >> 16) as u8;
            rgba[i * 4 + 1] = (p >> 8) as u8;
            rgba[i * 4 + 2] = p as u8;
            rgba[i * 4 + 3] = 255;
        }
        let img = image::RgbaImage::from_raw(self.w as u32, self.h as u32, rgba).unwrap();
        let _ = img.save(path);
    }
}
