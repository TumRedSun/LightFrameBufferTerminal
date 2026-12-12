// SPDX-License-Identifier: GPL-3.0-only
//! DRM/KMS multi-monitor backend (dumb buffers, no GBM/EGL).
//!
//! Opens every connected monitor as a separate [`DrmScreen`]: one dumb
//! XRGB8888 buffer + one framebuffer per connected connector, presented via
//! `SetCrtc` (a plain modeset flip; no page-flip event handling needed).
//!
//! The `drm` crate (pure Rust, no C linking, musl/arm32 friendly) provides
//! the safe ioctl wrappers; raw pointers are only used for the mmap'd dumb
//! buffer, mirroring `fb.rs`.

use crate::screen::Screen;
use drm::buffer::{Buffer as _, DrmFourcc};
use drm::control::dumbbuffer::DumbBuffer;
use drm::control::{
    connector, crtc, encoder, framebuffer, Device as ControlDevice, Mode, ModeTypeFlags,
    ResourceHandles,
};
use drm::Device;
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::io::{AsFd, BorrowedFd};
use std::sync::Arc;

/// Minimal DRM device wrapper: implements [`drm::Device`] over an owned fd.
struct Card {
    file: File,
}

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl Device for Card {}
impl ControlDevice for Card {}

pub struct DrmScreen {
    /// Shared DRM fd; the dumb buffer and framebuffer live on *this* fd,
    /// so all screens of a card keep it alive.
    card: Arc<Card>,
    connector: connector::Handle,
    crtc: crtc::Handle,
    mode: Mode,
    fb: framebuffer::Handle,
    dumb: Option<DumbBuffer>,
    /// mmap'd dumb buffer (freed with munmap in Drop).
    map: *mut u8,
    map_len: usize,
    stride: usize,
    width: usize,
    height: usize,
    name: String,
    /// Set after the first SetCrtc failure; further presents are skipped
    /// (diagnostic printed once, no spam).
    present_failed: bool,
    present_warned: bool,
}

// SAFETY: DrmScreen owns its mmap'd memory (`map`/`map_len`) and all DRM
// handles; nothing aliases it. `Arc<Card>` is Send because `Card` holds a
// plain `File`. The backend is used from the main thread only, but nothing
// prevents safe transfer across threads.
unsafe impl Send for DrmScreen {}

impl DrmScreen {
    /// Open every connected output on every DRM card. Returns `None` if no
    /// usable card/connector exists (also the case when `/dev/dri` is absent).
    pub fn open_all() -> Option<Vec<DrmScreen>> {
        let entries = match std::fs::read_dir("/dev/dri") {
            Ok(e) => e,
            Err(_) => return None, // no DRM subsystem at all: stay quiet
        };

        let mut cards: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("card") {
                cards.push(entry.path().to_string_lossy().into_owned());
            }
        }
        cards.sort();

        let mut screens = Vec::new();
        for path in &cards {
            match OpenOptions::new().read(true).write(true).open(path) {
                Ok(file) => {
                    let card = Card { file };
                    match open_card(card) {
                        Ok(mut v) => screens.append(&mut v),
                        Err(e) => eprintln!("lft: {path}: DRM setup failed: {e}"),
                    }
                }
                // ENOENT between read_dir and open: just skip this node.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => eprintln!("lft: {path}: cannot open: {e}"),
            }
        }

        if screens.is_empty() {
            None
        } else {
            Some(screens)
        }
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    /// Copy the XRGB u32 frame into the dumb buffer and flip via SetCrtc.
    pub fn present(&mut self, buf: &[u32]) {
        if self.present_failed {
            return;
        }
        let (w, h) = (self.width, self.height);
        if buf.len() < w * h {
            if !self.present_warned {
                eprintln!(
                    "lft: {}: present buffer too small ({} < {w}x{h}); disabling screen",
                    self.name,
                    buf.len()
                );
                self.present_warned = true;
            }
            self.present_failed = true;
            return;
        }

        // SAFETY: `map` points to `map_len` bytes from mmap of the dumb
        // buffer; copy_frame stays within stride*h bytes of it.
        unsafe {
            let dst = std::slice::from_raw_parts_mut(self.map, self.map_len);
            copy_frame(dst, self.stride, buf, w, h);
        }

        // Flip: attach our (cached) framebuffer to the CRTC on this connector.
        if let Err(e) = self.card.set_crtc(
            self.crtc,
            Some(self.fb),
            (0, 0),
            &[self.connector],
            Some(self.mode),
        ) {
            // Typically means we lost DRM master (e.g. a compositor took it);
            // degrade gracefully instead of retrying forever.
            eprintln!(
                "lft: {}: SetCrtc failed ({e}); disabling this screen",
                self.name
            );
            self.present_failed = true;
        }
    }

    pub fn name(&self) -> String {
        self.name.clone()
    }
}

impl Drop for DrmScreen {
    fn drop(&mut self) {
        // SAFETY: `map`/`map_len` were produced by mmap in `setup_connector`
        // and are not unmapped anywhere else.
        unsafe {
            libc::munmap(self.map as *mut libc::c_void, self.map_len);
        }
        let _ = self.card.destroy_framebuffer(self.fb);
        if let Some(dumb) = self.dumb.take() {
            let _ = self.card.destroy_dumb_buffer(dumb);
        }
        // Release master if we are the last user of this card fd. Errors are
        // ignored: we may not be master at all.
        if Arc::strong_count(&self.card) == 1 {
            let _ = self.card.release_master_lock();
        }
    }
}

impl Screen for DrmScreen {
    fn width(&self) -> usize {
        DrmScreen::width(self)
    }
    fn height(&self) -> usize {
        DrmScreen::height(self)
    }
    fn present(&mut self, buf: &[u32]) {
        DrmScreen::present(self, buf)
    }
    fn name(&self) -> String {
        DrmScreen::name(self)
    }
}

/// Set up one card: try to become master (non-fatal), then one screen per
/// connected connector.
fn open_card(card: Card) -> io::Result<Vec<DrmScreen>> {
    let card = Arc::new(card);
    if let Err(e) = card.acquire_master_lock() {
        // Non-fatal: we may be on our own VT as root already, or a compositor
        // holds master and SetCrtc will fail per-screen below.
        eprintln!("lft: drm: SetMaster failed ({e}); continuing anyway");
    }

    let res = card.resource_handles()?;
    let mut screens = Vec::new();

    // CRTC allocation must consider every connector on this card: a CRTC
    // already bound to some encoder (by us or anyone else) is off limits.
    let mut used_crtcs: HashSet<crtc::Handle> = HashSet::new();
    for &conn_h in res.connectors() {
        if let Ok(conn) = card.get_connector(conn_h, false) {
            if let Some(enc_h) = conn.current_encoder() {
                if let Ok(enc) = card.get_encoder(enc_h) {
                    if let Some(c) = enc.crtc() {
                        used_crtcs.insert(c);
                    }
                }
            }
        }
    }
    // A CRTC scanning out a framebuffer without a bound connector is in use too.
    for &crtc_h in res.crtcs() {
        if let Ok(info) = card.get_crtc(crtc_h) {
            if info.framebuffer().is_some() {
                used_crtcs.insert(crtc_h);
            }
        }
    }

    for &conn_h in res.connectors() {
        let conn = match card.get_connector(conn_h, false) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("lft: drm: get_connector({conn_h:?}) failed: {e}");
                continue;
            }
        };
        if conn.state() != connector::State::Connected {
            continue;
        }
        let mode = match pick_mode(&conn) {
            Some(m) => m,
            None => {
                eprintln!("lft: drm: connector {conn} has no modes; skipping");
                continue;
            }
        };
        let crtc_h = match pick_crtc(&card, &res, &conn, &used_crtcs) {
            Some(c) => c,
            None => {
                eprintln!("lft: drm: no free CRTC for connector {conn}; skipping");
                continue;
            }
        };

        let name = format!("drm:{conn}");
        let (dumb, map, map_len, stride, fb) = match setup_connector(&card, mode) {
            Ok(parts) => parts,
            Err(e) => {
                eprintln!("lft: {name}: dumb buffer setup failed: {e}");
                continue;
            }
        };

        // Bring the CRTC up now; if we lack master this fails here and the
        // screen is dropped instead of failing on every present.
        if let Err(e) = card.set_crtc(crtc_h, Some(fb), (0, 0), &[conn_h], Some(mode)) {
            eprintln!("lft: {name}: initial SetCrtc failed ({e}); dropping screen");
            // SAFETY: same invariants as Drop::drop above.
            unsafe {
                libc::munmap(map as *mut libc::c_void, map_len);
            }
            let _ = card.destroy_framebuffer(fb);
            let _ = card.destroy_dumb_buffer(dumb);
            continue;
        }

        used_crtcs.insert(crtc_h);
        let (w, h) = mode.size();
        screens.push(DrmScreen {
            card: Arc::clone(&card),
            connector: conn_h,
            crtc: crtc_h,
            mode,
            fb,
            dumb: Some(dumb),
            map,
            map_len,
            stride,
            width: usize::from(w),
            height: usize::from(h),
            name,
            present_failed: false,
            present_warned: false,
        });
    }

    Ok(screens)
}

type SetupParts = (DumbBuffer, *mut u8, usize, usize, framebuffer::Handle);

/// Map `dumb` and return its raw base pointer, leaking the RAII mapping so
/// the caller owns the munmap (the mapping would otherwise borrow `dumb`).
fn map_dumb_buffer_raw(card: &Card, dumb: &mut DumbBuffer) -> io::Result<*mut u8> {
    let mut mapping = card.map_dumb_buffer(dumb)?;
    let ptr = mapping.as_mut().as_mut_ptr();
    std::mem::forget(mapping);
    Ok(ptr)
}

/// Create a dumb XRGB8888 buffer for `mode`, mmap it and wrap it in a
/// framebuffer. On failure everything created so far is torn down.
fn setup_connector(card: &Card, mode: Mode) -> io::Result<SetupParts> {
    let (mw, mh) = mode.size();
    let (w, h) = (u32::from(mw), u32::from(mh));
    if w == 0 || h == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "degenerate mode geometry",
        ));
    }

    let mut dumb = card.create_dumb_buffer((w, h), DrmFourcc::Xrgb8888, 32)?;
    let stride = dumb.pitch() as usize;
    if stride < w as usize * 4 {
        let _ = card.destroy_dumb_buffer(dumb);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bogus dumb buffer pitch",
        ));
    }
    // Kernel-backed dumb buffers are pitch*height bytes (pitch may include
    // per-line padding); this is also what map_dumb_buffer will map.
    let map_len = stride * h as usize;

    // Map, grab the raw pointer, then forget the RAII mapping: we take over
    // munmap duty (the mapping borrows the buffer, so it cannot be stored).
    let map = map_dumb_buffer_raw(card, &mut dumb)?;

    // depth 24 / bpp 32 == XRGB8888, the classic legacy AddFB layout.
    let fb = match card.add_framebuffer(&dumb, 24, 32) {
        Ok(fb) => fb,
        Err(e) => {
            // SAFETY: `map` was just created and not shared.
            unsafe {
                libc::munmap(map as *mut libc::c_void, map_len);
            }
            let _ = card.destroy_dumb_buffer(dumb);
            return Err(e);
        }
    };

    Ok((dumb, map, map_len, stride, fb))
}

/// Find a CRTC for this connector: prefer the one its current encoder is
/// bound to, otherwise any CRTC in some encoder's `possible_crtcs` mask that
/// is not yet claimed (`used_crtcs`).
fn pick_crtc(
    card: &Card,
    res: &ResourceHandles,
    conn: &connector::Info,
    used_crtcs: &HashSet<crtc::Handle>,
) -> Option<crtc::Handle> {
    fn try_encoder(
        card: &Card,
        res: &ResourceHandles,
        enc_h: encoder::Handle,
        used: &HashSet<crtc::Handle>,
    ) -> Option<crtc::Handle> {
        let enc = card.get_encoder(enc_h).ok()?;
        if let Some(c) = enc.crtc() {
            if !used.contains(&c) {
                return Some(c);
            }
        }
        res.filter_crtcs(enc.possible_crtcs())
            .into_iter()
            .find(|c| !used.contains(c))
    }

    if let Some(cur) = conn.current_encoder() {
        if let Some(c) = try_encoder(card, res, cur, used_crtcs) {
            return Some(c);
        }
    }
    for &enc_h in conn.encoders() {
        if let Some(c) = try_encoder(card, res, enc_h, used_crtcs) {
            return Some(c);
        }
    }
    None
}

/// Choose the connector's PREFERRED mode, falling back to the first mode.
fn pick_mode(conn: &connector::Info) -> Option<Mode> {
    let modes = conn.modes();
    let preferred: Vec<bool> = modes
        .iter()
        .map(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
        .collect();
    preferred_index(&preferred).and_then(|i| modes.get(i).copied())
}

/// Index of the first preferred entry, else 0, else None for an empty list.
fn preferred_index(is_preferred: &[bool]) -> Option<usize> {
    if is_preferred.is_empty() {
        None
    } else {
        is_preferred.iter().position(|&p| p).or(Some(0))
    }
}

/// Copy an XRGB u32 frame into a dumb buffer respecting the stride (line
/// bytes may exceed `w * 4`). Rows are truncated at the first out-of-bounds
/// access; the function never panics.
fn copy_frame(dst: &mut [u8], stride: usize, src: &[u32], w: usize, h: usize) {
    if w == 0 || h == 0 || stride < w * 4 {
        return;
    }
    for row in 0..h {
        let dst_row = match dst.get_mut(row * stride..row * stride + w * 4) {
            Some(r) => r,
            None => return,
        };
        let src_row = match src.get(row * w..row * w + w) {
            Some(r) => r,
            None => return,
        };
        if stride == w * 4 {
            // Fast path: contiguous native-endian XRGB8888, plain memcpy.
            // SAFETY: src_row is `w * 4` bytes of u32s viewed as bytes.
            let bytes = unsafe { std::slice::from_raw_parts(src_row.as_ptr() as *const u8, w * 4) };
            dst_row.copy_from_slice(bytes);
        } else {
            // Slow path: stride padding between rows.
            for (dp, p) in dst_row.chunks_exact_mut(4).zip(src_row.iter()) {
                dp.copy_from_slice(&p.to_ne_bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_frame_contiguous_fast_path() {
        let w = 3;
        let h = 2;
        let src: Vec<u32> = vec![
            0x00102030, 0x00405060, 0x00a0b0c0, // row 0
            0xff010203, 0x00000000, 0x00ffffff, // row 1
        ];
        let stride = w * 4;
        let mut dst = vec![0u8; stride * h + 8]; // trailing slack must stay 0
        copy_frame(&mut dst, stride, &src, w, h);
        for (i, p) in src.iter().enumerate() {
            let got = u32::from_ne_bytes(dst[i * 4..i * 4 + 4].try_into().unwrap());
            assert_eq!(got, *p, "pixel {i}");
        }
        assert!(dst[stride * h..].iter().all(|&b| b == 0), "slack clobbered");
    }

    #[test]
    fn copy_frame_strided_slow_path() {
        let w = 2;
        let h = 3;
        let stride = 16; // w * 4 == 8, 8 bytes of padding per row
        let src: Vec<u32> = (0..w * h).map(|i| 0x00abcdef + i as u32).collect();
        let mut dst = vec![0xaau8; stride * h];
        copy_frame(&mut dst, stride, &src, w, h);
        for row in 0..h {
            for col in 0..w {
                let off = row * stride + col * 4;
                let got = u32::from_ne_bytes(dst[off..off + 4].try_into().unwrap());
                assert_eq!(got, src[row * w + col], "row {row} col {col}");
            }
            let pad = &dst[row * stride + w * 4..(row + 1) * stride];
            assert!(
                pad.iter().all(|&b| b == 0xaa),
                "padding clobbered in row {row}"
            );
        }
    }

    #[test]
    fn copy_frame_short_dst_and_bad_stride_never_panics() {
        let src = [1u32, 2, 3, 4, 5, 6];

        // Tight-stride dst that fits exactly one row: only row 0 is written,
        // then copying stops instead of panicking.
        let mut dst = vec![0u8; 4];
        copy_frame(&mut dst, 4, &src, 1, 6);
        let got = u32::from_ne_bytes(dst[..4].try_into().unwrap());
        assert_eq!(got, 1);

        // Strided dst too small for even one full row: nothing is written.
        let mut dst = vec![0u8; 4];
        copy_frame(&mut dst, 16, &src, 4, 4);
        assert!(dst.iter().all(|&b| b == 0));

        // stride < w * 4 is rejected up front; degenerate width is a no-op.
        let mut dst = vec![0u8; 32];
        copy_frame(&mut dst, 4, &src, 4, 4);
        copy_frame(&mut dst, 16, &src, 0, 4);
        assert!(dst.iter().all(|&b| b == 0));
    }

    #[test]
    fn preferred_mode_selection() {
        assert_eq!(preferred_index(&[]), None);
        assert_eq!(preferred_index(&[false]), Some(0));
        assert_eq!(preferred_index(&[false, true, false]), Some(1));
        assert_eq!(preferred_index(&[false, false, false]), Some(0));
        assert_eq!(preferred_index(&[true, true]), Some(0));
    }

    #[test]
    fn open_all_without_dri_degrades_gracefully() {
        // Must not panic; on a machine without /dev/dri (CI, containers) the
        // result is None. On real hardware we at least validate geometry.
        match DrmScreen::open_all() {
            None => {} // expected: no DRM available
            Some(screens) => {
                for s in screens {
                    assert!(s.width() > 0 && s.height() > 0);
                    assert!(s.name().starts_with("drm:"));
                }
            }
        }
    }
}
