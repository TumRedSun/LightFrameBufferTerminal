// SPDX-License-Identifier: GPL-3.0-only
//! Direct framebuffer output (/dev/fb0) via ioctls + mmap.
//! Pixels are written as native-endian u32 XRGB, converted per-format.

use std::fs::File;
use std::os::unix::io::AsRawFd;

const FBIOGET_VSCREENINFO: u64 = 0x4600;
const FBIOGET_FSCREENINFO: u64 = 0x4602;

// glibc's ioctl takes c_ulong, musl's takes c_int.
#[cfg(target_env = "musl")]
fn ioctl_req(req: u64) -> libc::c_int {
    req as libc::c_int
}
#[cfg(not(target_env = "musl"))]
fn ioctl_req(req: u64) -> libc::c_ulong {
    req as libc::c_ulong
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FbVarScreeninfo {
    xres: u32,
    yres: u32,
    xres_virtual: u32,
    yres_virtual: u32,
    xoffset: u32,
    yoffset: u32,
    bits_per_pixel: u32,
    grayscale: u32,
    red_offset: u32,
    red_length: u32,
    red_msb_right: u32,
    green_offset: u32,
    green_length: u32,
    green_msb_right: u32,
    blue_offset: u32,
    blue_length: u32,
    blue_msb_right: u32,
    transp_offset: u32,
    transp_length: u32,
    transp_msb_right: u32,
    nonstd: u32,
    activate: u32,
    height: u32,
    width: u32,
    accel_flags: u32,
    pixclock: u32,
    left_margin: u32,
    right_margin: u32,
    upper_margin: u32,
    lower_margin: u32,
    hsync_len: u32,
    vsync_len: u32,
    sync: u32,
    vmode: u32,
    rotate: u32,
    colorspace: u32,
    reserved: [u32; 4],
}

#[repr(C)]
struct FbFixScreeninfo {
    id: [u8; 16],
    smem_start: libc::c_ulong,
    smem_len: u32,
    kind: u32,
    type_aux: u32,
    visual: u32,
    xpanstep: u16,
    ypanstep: u16,
    ywrapstep: u16,
    line_length: u32,
    mmio_start: libc::c_ulong,
    mmio_len: u32,
    accel: u32,
    capabilities: u16,
    reserved: [u16; 2],
}

impl Default for FbFixScreeninfo {
    fn default() -> Self {
        Self {
            id: [0; 16],
            smem_start: 0,
            smem_len: 0,
            kind: 0,
            type_aux: 0,
            visual: 0,
            xpanstep: 0,
            ypanstep: 0,
            ywrapstep: 0,
            line_length: 0,
            mmio_start: 0,
            mmio_len: 0,
            accel: 0,
            capabilities: 0,
            reserved: [0; 2],
        }
    }
}

pub struct FbScreen {
    file: File,
    map: *mut u8,
    map_len: usize,
    pub width: usize,
    pub height: usize,
    pitch: usize,
    /// Pack (r, g, b) into the framebuffer's native format.
    pack: fn(r: u8, g: u8, b: u8) -> u32,
}

impl FbScreen {
    pub fn open() -> Option<FbScreen> {
        let path = std::env::var("LFT_FB").unwrap_or_else(|_| "/dev/fb0".into());
        let file = File::open(&path)
            .ok()
            .or_else(|| File::options().write(true).open(&path).ok())?;
        let fd = file.as_raw_fd();

        let mut var = FbVarScreeninfo::default();
        let mut fix = FbFixScreeninfo::default();
        unsafe {
            if libc::ioctl(fd, ioctl_req(FBIOGET_VSCREENINFO), &mut var as *mut _) != 0 {
                eprintln!("lft: {path}: FBIOGET_VSCREENINFO failed");
                return None;
            }
            if libc::ioctl(fd, ioctl_req(FBIOGET_FSCREENINFO), &mut fix as *mut _) != 0 {
                eprintln!("lft: {path}: FBIOGET_FSCREENINFO failed");
                return None;
            }
        }

        let bpp = var.bits_per_pixel as usize;
        if bpp != 32 && bpp != 24 {
            eprintln!("lft: {path}: unsupported bpp {bpp}, need 24 or 32");
            return None;
        }

        let width = var.xres as usize;
        let height = var.yres as usize;
        let pitch = fix.line_length as usize;
        if width == 0 || height == 0 || pitch == 0 {
            eprintln!("lft: {path}: degenerate geometry");
            return None;
        }

        let map_len = pitch * (var.yres_virtual.max(var.yres) as usize);
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if map == libc::MAP_FAILED {
            eprintln!("lft: {path}: mmap failed");
            return None;
        }

        // Build the pixel packer from channel offsets.
        fn pack_generic(ro: u32, go: u32, bo: u32, bpp: usize) -> fn(u8, u8, u8) -> u32 {
            match (ro, go, bo, bpp) {
                // 32-bit layouts, offsets 0/8/16 (transp takes 24)
                (16, 8, 0, 32) => pack_native_rgb,
                (0, 8, 16, 32) => pack_native_bgr,
                (8, 16, 24, 32) => {
                    |r, g, b| ((r as u32) << 24) | ((g as u32) << 16) | ((b as u32) << 8)
                }
                (24, 16, 8, 32) => {
                    |r, g, b| ((r as u32) << 24) | ((g as u32) << 16) | ((b as u32) << 8)
                }
                (0, 16, 24, 32) => {
                    |r, g, b| ((b as u32) << 24) | ((g as u32) << 16) | ((r as u32) << 8)
                }
                _ => pack_native_rgb,
            }
        }
        fn pack_native_rgb(r: u8, g: u8, b: u8) -> u32 {
            ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
        }
        fn pack_native_bgr(r: u8, g: u8, b: u8) -> u32 {
            ((b as u32) << 16) | ((g as u32) << 8) | (r as u32)
        }
        let pack = pack_generic(var.red_offset, var.green_offset, var.blue_offset, bpp);

        Some(FbScreen {
            file,
            map: map as *mut u8,
            map_len,
            width,
            height,
            pitch,
            pack,
        })
    }

    /// Present a full-screen XRGB u32 buffer (width x height).
    pub fn present(&mut self, buf: &[u32]) {
        let (w, h) = (self.width, self.height);
        let bpp = 4;
        unsafe {
            for row in 0..h {
                let src = &buf[row * w..(row + 1) * w];
                let dst = self.map.add(row * self.pitch);
                if self.pitch == w * bpp {
                    // Fast path: native XRGB matches, one memcpy.
                    std::ptr::copy_nonoverlapping(src.as_ptr() as *const u8, dst, w * bpp);
                } else {
                    // General path: repack pixel by pixel using the screen format.
                    let pack = self.pack;
                    for col in 0..w {
                        let p = src[col];
                        let (r, g, b) = (rgb_r(p), rgb_g(p), rgb_b(p));
                        let out = pack(r, g, b);
                        let off = col * bpp;
                        if bpp == 4 {
                            std::ptr::copy_nonoverlapping(
                                &out as *const u32 as *const u8,
                                dst.add(off),
                                4,
                            );
                        } else {
                            *dst.add(off) = (out & 0xff) as u8;
                            *dst.add(off + 1) = ((out >> 8) & 0xff) as u8;
                            *dst.add(off + 2) = ((out >> 16) & 0xff) as u8;
                        }
                    }
                }
            }
        }
    }
}

impl Drop for FbScreen {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.map as *mut libc::c_void, self.map_len);
        }
        self.file.sync_all().ok();
    }
}

// SAFETY: the mmap pointer is owned exclusively by this struct and only ever
// used from the main thread (present()); the File handle is a normal fd.
unsafe impl Send for FbScreen {}

pub fn rgb_r(p: u32) -> u8 {
    (p >> 16) as u8
}
pub fn rgb_g(p: u32) -> u8 {
    (p >> 8) as u8
}
pub fn rgb_b(p: u32) -> u8 {
    p as u8
}

/// Normal blend: src over dst, both XRGB opaque values, src alpha 0..=255.
#[inline]
pub fn blend(dst: u32, src: u32, alpha: u32) -> u32 {
    if alpha >= 255 {
        return src;
    }
    if alpha == 0 {
        return dst;
    }
    let a = alpha as u32;
    let inv = 255 - a;
    let r = (rgb_r(src) as u32 * a + rgb_r(dst) as u32 * inv) / 255;
    let g = (rgb_g(src) as u32 * a + rgb_g(dst) as u32 * inv) / 255;
    let b = (rgb_b(src) as u32 * a + rgb_b(dst) as u32 * inv) / 255;
    (r << 16) | (g << 8) | b
}
