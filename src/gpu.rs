// SPDX-License-Identifier: GPL-3.0-only
//! GPU-accelerated frame compositor.
//!
//! Creates an OpenGL ES 2 / desktop-GL context entirely at runtime:
//!   1. EGL: dlopen libEGL.so.1/libEGL.so, surfaceless context (or 1x1 pbuffer).
//!   2. GLX: dlopen libX11.so.6 + libGL.so.1, hidden window, glXMakeCurrent.
//! No link-time GL dependency, no new crates — pure libc dlopen/dlsym FFI,
//! cross-compilable for gnu/musl targets on x86_64/i686/armv7/aarch64.
//!
//! Rendering pipeline per frame:
//!   bg (opaque, blending off) -> solids (one batch) -> glyphs (one batch),
//! into an offscreen FBO RGBA8 texture when supported, else the default
//! framebuffer. Then glReadPixels + row flip + RGBA->XRGB conversion.
//! Row 0 of the output is the TOP of the screen (Y flipped in clip space).
//!
//! Any failure degrades gracefully (Option/bool); the code never panics.

#![allow(non_snake_case)]
use crate::frame::{Frame, GlyphAtlas};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const GL_FALSE: u8 = 0;
const GL_FLOAT: u32 = 0x1406;
const GL_TRIANGLES: u32 = 0x0004;
const GL_NEAREST: u32 = 0x2600;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_CLAMP_TO_EDGE: u32 = 0x812F;
const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_RGBA: u32 = 0x1908;
const GL_ALPHA: u32 = 0x1906;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_SRC_ALPHA: u32 = 0x0302;
const GL_ONE_MINUS_SRC_ALPHA: u32 = 0x0303;
const GL_BLEND: u32 = 0x0BE2;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_VERTEX_SHADER: u32 = 0x8B31;
const GL_FRAGMENT_SHADER: u32 = 0x8B30;
const GL_COMPILE_STATUS: u32 = 0x8B81;
const GL_LINK_STATUS: u32 = 0x8B82;
const GL_ARRAY_BUFFER: u32 = 0x8892;
const GL_STATIC_DRAW: u32 = 0x88E4;
const GL_FRAMEBUFFER: u32 = 0x8D40;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE1;
const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;
const GL_RENDERER: u32 = 0x1F01;

const EGL_DEFAULT_DISPLAY: *mut libc::c_void = std::ptr::null_mut();
const EGL_NO_SURFACE: *mut libc::c_void = std::ptr::null_mut();
const EGL_NO_CONTEXT: *mut libc::c_void = std::ptr::null_mut();
const EGL_SURFACE_TYPE: i32 = 0x3033;
const EGL_PBUFFER_BIT: i32 = 0x0001;
const EGL_RENDERABLE_TYPE: i32 = 0x3040;
const EGL_OPENGL_ES2_BIT: i32 = 0x0004;
const EGL_OPENGL_BIT: i32 = 0x0008;
const EGL_ALPHA_SIZE: i32 = 0x3021;
const EGL_BLUE_SIZE: i32 = 0x3022;
const EGL_GREEN_SIZE: i32 = 0x3023;
const EGL_RED_SIZE: i32 = 0x3024;
const EGL_NONE: i32 = 0x3038;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_WIDTH: i32 = 0x3057;
const EGL_EXTENSIONS: i32 = 0x3055;
const EGL_OPENGL_ES_API: u32 = 0x30A0;
const EGL_OPENGL_API: u32 = 0x30A2;
const EGL_CONTEXT_CLIENT_VERSION: i32 = 0x3098;

const GLX_RGBA: i32 = 4;
const GLX_DOUBLEBUFFER: i32 = 5;
const GLX_RED_SIZE: i32 = 8;
const GLX_GREEN_SIZE: i32 = 9;
const GLX_BLUE_SIZE: i32 = 10;
const GLX_ALPHA_SIZE: i32 = 11;
const GLX_NONE: i32 = 0;

// ---------------------------------------------------------------------------
// dlopen / dlsym helpers
// ---------------------------------------------------------------------------

fn dlopen_any(names: &[&str]) -> Option<*mut libc::c_void> {
    for n in names {
        if let Ok(c) = std::ffi::CString::new(*n) {
            let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if !h.is_null() {
                return Some(h);
            }
        }
    }
    None
}

/// dlsym a symbol across several handles (first hit wins).
fn sym<T: Copy>(handles: &[*mut libc::c_void], name: &str) -> Option<T> {
    let c = std::ffi::CString::new(name).ok()?;
    for h in handles {
        let p = unsafe { libc::dlsym(*h, c.as_ptr()) };
        if !p.is_null() {
            // SAFETY: dlsym returned a valid non-null function pointer; the
            // caller guarantees the signature via T.
            return Some(unsafe { std::mem::transmute_copy(&p) });
        }
    }
    None
}

fn find_sub(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || hay.len() < needle.len() {
        return false;
    }
    (0..=hay.len() - needle.len()).any(|i| &hay[i..i + needle.len()] == needle)
}

// ---------------------------------------------------------------------------
// GL function table (shared EGL/GLES + GLX/desktop — ABI-identical entries)
// ---------------------------------------------------------------------------

type PFN_glCreateShader = unsafe extern "system" fn(u32) -> u32;
type PFN_glShaderSource = unsafe extern "system" fn(u32, i32, *const *const u8, *const i32);
type PFN_glCompileShader = unsafe extern "system" fn(u32);
type PFN_glGetShaderiv = unsafe extern "system" fn(u32, u32, *mut i32);
type PFN_glGetShaderInfoLog = unsafe extern "system" fn(u32, i32, *mut i32, *mut u8);
type PFN_glCreateProgram = unsafe extern "system" fn() -> u32;
type PFN_glAttachShader = unsafe extern "system" fn(u32, u32);
type PFN_glLinkProgram = unsafe extern "system" fn(u32);
type PFN_glGetProgramiv = unsafe extern "system" fn(u32, u32, *mut i32);
type PFN_glGetUniformLocation = unsafe extern "system" fn(u32, *const u8) -> i32;
type PFN_glGetAttribLocation = unsafe extern "system" fn(u32, *const u8) -> i32;
type PFN_glUseProgram = unsafe extern "system" fn(u32);
type PFN_glGenTextures = unsafe extern "system" fn(i32, *mut u32);
type PFN_glDeleteTextures = unsafe extern "system" fn(i32, *const u32);
type PFN_glBindTexture = unsafe extern "system" fn(u32, u32);
type PFN_glTexImage2D =
    unsafe extern "system" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const libc::c_void);
type PFN_glTexSubImage2D =
    unsafe extern "system" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const libc::c_void);
type PFN_glTexParameteri = unsafe extern "system" fn(u32, u32, i32);
type PFN_glGenFramebuffers = unsafe extern "system" fn(i32, *mut u32);
type PFN_glDeleteFramebuffers = unsafe extern "system" fn(i32, *const u32);
type PFN_glBindFramebuffer = unsafe extern "system" fn(u32, u32);
type PFN_glFramebufferTexture2D = unsafe extern "system" fn(u32, u32, u32, u32, i32);
type PFN_glCheckFramebufferStatus = unsafe extern "system" fn(u32) -> u32;
type PFN_glGenBuffers = unsafe extern "system" fn(i32, *mut u32);
type PFN_glDeleteBuffers = unsafe extern "system" fn(i32, *const u32);
type PFN_glBindBuffer = unsafe extern "system" fn(u32, u32);
type PFN_glBufferData = unsafe extern "system" fn(u32, isize, *const libc::c_void, u32);
type PFN_glVertexAttribPointer =
    unsafe extern "system" fn(u32, i32, u32, u8, i32, *const libc::c_void);
type PFN_glEnableVertexAttribArray = unsafe extern "system" fn(u32);
type PFN_glDrawArrays = unsafe extern "system" fn(u32, i32, i32);
type PFN_glBlendFunc = unsafe extern "system" fn(u32, u32);
type PFN_glViewport = unsafe extern "system" fn(i32, i32, i32, i32);
type PFN_glReadPixels = unsafe extern "system" fn(i32, i32, i32, i32, u32, u32, *mut libc::c_void);
type PFN_glPixelStorei = unsafe extern "system" fn(u32, i32);
type PFN_glClearColor = unsafe extern "system" fn(f32, f32, f32, f32);
type PFN_glClear = unsafe extern "system" fn(u32);
type PFN_glEnable = unsafe extern "system" fn(u32);
type PFN_glDisable = unsafe extern "system" fn(u32);
type PFN_glGetString = unsafe extern "system" fn(u32) -> *const u8;
type PFN_glUniform1f = unsafe extern "system" fn(i32, f32);
type PFN_glUniform1i = unsafe extern "system" fn(i32, i32);

#[derive(Clone, Copy, Default)]
struct GpuFns {
    glCreateShader: Option<PFN_glCreateShader>,
    glShaderSource: Option<PFN_glShaderSource>,
    glCompileShader: Option<PFN_glCompileShader>,
    glGetShaderiv: Option<PFN_glGetShaderiv>,
    glGetShaderInfoLog: Option<PFN_glGetShaderInfoLog>,
    glCreateProgram: Option<PFN_glCreateProgram>,
    glAttachShader: Option<PFN_glAttachShader>,
    glLinkProgram: Option<PFN_glLinkProgram>,
    glGetProgramiv: Option<PFN_glGetProgramiv>,
    glGetUniformLocation: Option<PFN_glGetUniformLocation>,
    glGetAttribLocation: Option<PFN_glGetAttribLocation>,
    glUseProgram: Option<PFN_glUseProgram>,
    glGenTextures: Option<PFN_glGenTextures>,
    glDeleteTextures: Option<PFN_glDeleteTextures>,
    glBindTexture: Option<PFN_glBindTexture>,
    glTexImage2D: Option<PFN_glTexImage2D>,
    glTexSubImage2D: Option<PFN_glTexSubImage2D>,
    glTexParameteri: Option<PFN_glTexParameteri>,
    glGenFramebuffers: Option<PFN_glGenFramebuffers>,
    glDeleteFramebuffers: Option<PFN_glDeleteFramebuffers>,
    glBindFramebuffer: Option<PFN_glBindFramebuffer>,
    glFramebufferTexture2D: Option<PFN_glFramebufferTexture2D>,
    glCheckFramebufferStatus: Option<PFN_glCheckFramebufferStatus>,
    glGenBuffers: Option<PFN_glGenBuffers>,
    glDeleteBuffers: Option<PFN_glDeleteBuffers>,
    glBindBuffer: Option<PFN_glBindBuffer>,
    glBufferData: Option<PFN_glBufferData>,
    glVertexAttribPointer: Option<PFN_glVertexAttribPointer>,
    glEnableVertexAttribArray: Option<PFN_glEnableVertexAttribArray>,
    glDrawArrays: Option<PFN_glDrawArrays>,
    glBlendFunc: Option<PFN_glBlendFunc>,
    glViewport: Option<PFN_glViewport>,
    glReadPixels: Option<PFN_glReadPixels>,
    glPixelStorei: Option<PFN_glPixelStorei>,
    glClearColor: Option<PFN_glClearColor>,
    glClear: Option<PFN_glClear>,
    glEnable: Option<PFN_glEnable>,
    glDisable: Option<PFN_glDisable>,
    glGetString: Option<PFN_glGetString>,
    glUniform1f: Option<PFN_glUniform1f>,
    glUniform1i: Option<PFN_glUniform1i>,
}

macro_rules! req {
    ($fns:ident, $handles:expr, $($field:ident : $name:literal),+ $(,)?) => {
        $(
            $fns.$field = sym($handles, $name);
            if $fns.$field.is_none() {
                return None;
            }
        )+
    };
}

/// Unwrap an optional GL fn pointer, returning false (CPU fallback) if absent.
macro_rules! fna {
    ($fns:expr, $field:ident) => {
        match $fns.$field {
            Some(f) => f,
            None => return false,
        }
    };
}

impl GpuFns {
    fn load(handles: &[*mut libc::c_void]) -> Option<GpuFns> {
        let mut f = GpuFns::default();
        req!(f, handles,
            glCreateShader: "glCreateShader",
            glShaderSource: "glShaderSource",
            glCompileShader: "glCompileShader",
            glGetShaderiv: "glGetShaderiv",
            glGetShaderInfoLog: "glGetShaderInfoLog",
            glCreateProgram: "glCreateProgram",
            glAttachShader: "glAttachShader",
            glLinkProgram: "glLinkProgram",
            glGetProgramiv: "glGetProgramiv",
            glGetUniformLocation: "glGetUniformLocation",
            glGetAttribLocation: "glGetAttribLocation",
            glUseProgram: "glUseProgram",
            glGenTextures: "glGenTextures",
            glDeleteTextures: "glDeleteTextures",
            glBindTexture: "glBindTexture",
            glTexImage2D: "glTexImage2D",
            glTexSubImage2D: "glTexSubImage2D",
            glTexParameteri: "glTexParameteri",
            glGenFramebuffers: "glGenFramebuffers",
            glDeleteFramebuffers: "glDeleteFramebuffers",
            glBindFramebuffer: "glBindFramebuffer",
            glFramebufferTexture2D: "glFramebufferTexture2D",
            glCheckFramebufferStatus: "glCheckFramebufferStatus",
            glGenBuffers: "glGenBuffers",
            glDeleteBuffers: "glDeleteBuffers",
            glBindBuffer: "glBindBuffer",
            glBufferData: "glBufferData",
            glVertexAttribPointer: "glVertexAttribPointer",
            glEnableVertexAttribArray: "glEnableVertexAttribArray",
            glDrawArrays: "glDrawArrays",
            glBlendFunc: "glBlendFunc",
            glViewport: "glViewport",
            glReadPixels: "glReadPixels",
            glPixelStorei: "glPixelStorei",
            glClearColor: "glClearColor",
            glClear: "glClear",
            glEnable: "glEnable",
            glDisable: "glDisable",
            glGetString: "glGetString",
            glUniform1f: "glUniform1f",
            glUniform1i: "glUniform1i",
        );
        Some(f)
    }
}

// ---------------------------------------------------------------------------
// Context creation
// ---------------------------------------------------------------------------

type PFN_eglGetDisplay = unsafe extern "system" fn(*mut libc::c_void) -> *mut libc::c_void;
type PFN_eglInitialize = unsafe extern "system" fn(*mut libc::c_void, *mut i32, *mut i32) -> u32;
type PFN_eglBindAPI = unsafe extern "system" fn(u32) -> u32;
type PFN_eglChooseConfig = unsafe extern "system" fn(
    *mut libc::c_void,
    *const i32,
    *mut *mut libc::c_void,
    i32,
    *mut i32,
) -> u32;
type PFN_eglCreateContext = unsafe extern "system" fn(
    *mut libc::c_void,
    *mut libc::c_void,
    *mut libc::c_void,
    *const i32,
) -> *mut libc::c_void;
type PFN_eglCreatePbufferSurface = unsafe extern "system" fn(
    *mut libc::c_void,
    *mut libc::c_void,
    *const i32,
) -> *mut libc::c_void;
type PFN_eglMakeCurrent = unsafe extern "system" fn(
    *mut libc::c_void,
    *mut libc::c_void,
    *mut libc::c_void,
    *mut libc::c_void,
) -> u32;
type PFN_eglQueryString = unsafe extern "system" fn(*mut libc::c_void, i32) -> *const libc::c_char;

struct EglData {
    lib: *mut libc::c_void,
    dpy: *mut libc::c_void,
    surf: *mut libc::c_void, // EGL_NO_SURFACE (null) for surfaceless
    ctx: *mut libc::c_void,
    surf_w: u32, // pbuffer size (1x1); 0 when surfaceless
    surf_h: u32,
}

impl Drop for EglData {
    fn drop(&mut self) {
        type PFN_eglDestroySurface =
            unsafe extern "system" fn(*mut libc::c_void, *mut libc::c_void) -> u32;
        type PFN_eglDestroyContext =
            unsafe extern "system" fn(*mut libc::c_void, *mut libc::c_void) -> u32;
        type PFN_eglTerminate = unsafe extern "system" fn(*mut libc::c_void) -> u32;
        unsafe {
            if let Some(f) = sym::<PFN_eglDestroySurface>(&[self.lib], "eglDestroySurface") {
                if !self.surf.is_null() {
                    f(self.dpy, self.surf);
                }
            }
            if let Some(f) = sym::<PFN_eglDestroyContext>(&[self.lib], "eglDestroyContext") {
                if !self.ctx.is_null() {
                    f(self.dpy, self.ctx);
                }
            }
            if let Some(f) = sym::<PFN_eglTerminate>(&[self.lib], "eglTerminate") {
                if !self.dpy.is_null() {
                    f(self.dpy);
                }
            }
        }
    }
}

type PFN_XOpenDisplay = unsafe extern "system" fn(*const libc::c_char) -> *mut libc::c_void;
type PFN_XDefaultScreen = unsafe extern "system" fn(*mut libc::c_void) -> libc::c_int;
type PFN_XRootWindow = unsafe extern "system" fn(*mut libc::c_void, libc::c_int) -> libc::c_ulong;
type PFN_XCreateSimpleWindow = unsafe extern "system" fn(
    *mut libc::c_void,
    libc::c_ulong,
    libc::c_int,
    libc::c_int,
    u32,
    u32,
    u32,
    libc::c_ulong,
    libc::c_ulong,
) -> libc::c_ulong;
type PFN_XDestroyWindow =
    unsafe extern "system" fn(*mut libc::c_void, libc::c_ulong) -> libc::c_int;
type PFN_XCloseDisplay = unsafe extern "system" fn(*mut libc::c_void) -> libc::c_int;
type PFN_glXChooseVisual =
    unsafe extern "system" fn(*mut libc::c_void, libc::c_int, *const i32) -> *mut libc::c_void;
type PFN_glXCreateContext = unsafe extern "system" fn(
    *mut libc::c_void,
    *mut libc::c_void,
    *mut libc::c_void,
    libc::c_int,
) -> *mut libc::c_void;
type PFN_glXMakeCurrent =
    unsafe extern "system" fn(*mut libc::c_void, libc::c_ulong, *mut libc::c_void) -> libc::c_int;
type PFN_glXDestroyContext = unsafe extern "system" fn(*mut libc::c_void, *mut libc::c_void);

struct GlxData {
    xlib: *mut libc::c_void,
    glxlib: *mut libc::c_void,
    dpy: *mut libc::c_void,
    win: libc::c_ulong,
    vis: *mut libc::c_void,
    ctx: *mut libc::c_void,
    win_w: u32,
    win_h: u32,
}

impl Drop for GlxData {
    fn drop(&mut self) {
        unsafe {
            if let Some(f) = sym::<PFN_glXDestroyContext>(&[self.glxlib], "glXDestroyContext") {
                if !self.ctx.is_null() {
                    f(self.dpy, self.ctx);
                }
            }
            if let Some(f) = sym::<PFN_XDestroyWindow>(&[self.xlib], "XDestroyWindow") {
                if self.win != 0 {
                    f(self.dpy, self.win);
                }
            }
            if let Some(f) = sym::<PFN_XCloseDisplay>(&[self.xlib], "XCloseDisplay") {
                if !self.dpy.is_null() {
                    f(self.dpy);
                }
            }
        }
    }
}

// SAFETY: these structs own raw library/display/context handles. They are not
// thread-safe, but they are only used from the thread that created them; no
// interior sharing exists.
unsafe impl Send for EglData {}
unsafe impl Send for GlxData {}
unsafe impl Send for GpuFns {}

struct GlContext {
    fns: GpuFns,
    is_gles: bool,
    /// Size of the default framebuffer (GLX window / EGL pbuffer); 0 = none.
    default_w: u32,
    default_h: u32,
    egl: Option<EglData>,
    glx: Option<GlxData>,
}

fn try_egl() -> Option<(EglData, GpuFns, bool)> {
    let lib = dlopen_any(&["libEGL.so.1", "libEGL.so"])?;
    let get_display: PFN_eglGetDisplay = sym(&[lib], "eglGetDisplay")?;
    let initialize: PFN_eglInitialize = sym(&[lib], "eglInitialize")?;
    let bind_api: PFN_eglBindAPI = sym(&[lib], "eglBindAPI")?;
    let choose_config: PFN_eglChooseConfig = sym(&[lib], "eglChooseConfig")?;
    let create_context: PFN_eglCreateContext = sym(&[lib], "eglCreateContext")?;
    let create_pbuffer: PFN_eglCreatePbufferSurface = sym(&[lib], "eglCreatePbufferSurface")?;
    let make_current: PFN_eglMakeCurrent = sym(&[lib], "eglMakeCurrent")?;
    let query_string: PFN_eglQueryString = sym(&[lib], "eglQueryString")?;

    unsafe {
        let dpy = get_display(EGL_DEFAULT_DISPLAY);
        if dpy.is_null() {
            return None;
        }
        let mut major: i32 = 0;
        let mut minor: i32 = 0;
        if initialize(dpy, &mut major, &mut minor) == 0 {
            return None;
        }

        // GL function table: prefer GLES libs, fall back to desktop GL libs.
        let mut gl_handles: Vec<*mut libc::c_void> = Vec::new();
        for names in [
            &["libGLESv2.so.2", "libGLESv2.so"][..],
            &["libGL.so.1", "libGL.so"][..],
            &["libOpenGL.so.0"][..],
        ] {
            if let Some(h) = dlopen_any(names) {
                gl_handles.push(h);
            }
        }
        let fns = GpuFns::load(&gl_handles)?;

        // Try GLES 2 first, then desktop GL.
        for &(api, renderable, es2_ctx, gles) in &[
            (EGL_OPENGL_ES_API, EGL_OPENGL_ES2_BIT, true, true),
            (EGL_OPENGL_API, EGL_OPENGL_BIT, false, false),
        ] {
            if bind_api(api) == 0 {
                continue;
            }
            let cfg_attribs: [i32; 13] = [
                EGL_SURFACE_TYPE,
                EGL_PBUFFER_BIT,
                EGL_RENDERABLE_TYPE,
                renderable,
                EGL_RED_SIZE,
                8,
                EGL_GREEN_SIZE,
                8,
                EGL_BLUE_SIZE,
                8,
                EGL_ALPHA_SIZE,
                8,
                EGL_NONE,
            ];
            let mut cfg: *mut libc::c_void = std::ptr::null_mut();
            let mut ncfg: i32 = 0;
            if choose_config(dpy, cfg_attribs.as_ptr(), &mut cfg, 1, &mut ncfg) == 0 || ncfg < 1 {
                continue;
            }
            let ctx_attrib: [i32; 3] = if es2_ctx {
                [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE]
            } else {
                [EGL_NONE, 0, EGL_NONE]
            };
            let ctx = create_context(dpy, cfg, EGL_NO_CONTEXT, ctx_attrib.as_ptr());
            if ctx.is_null() {
                continue;
            }

            // Surfaceless if EGL_KHR_surfaceless_context is present, else 1x1 pbuffer.
            let ext = query_string(dpy, EGL_EXTENSIONS);
            let surfaceless = !ext.is_null() && {
                let s = std::ffi::CStr::from_ptr(ext).to_bytes();
                find_sub(s, b"EGL_KHR_surfaceless_context")
            };

            let mut surf = EGL_NO_SURFACE;
            let mut surf_w: u32 = 0;
            let mut surf_h: u32 = 0;
            if !surfaceless {
                let pb: [i32; 5] = [EGL_WIDTH, 1, EGL_HEIGHT, 1, EGL_NONE];
                surf = create_pbuffer(dpy, cfg, pb.as_ptr());
                if surf.is_null() {
                    continue;
                }
                surf_w = 1;
                surf_h = 1;
            }
            if make_current(dpy, surf, surf, ctx) == 0 {
                continue;
            }
            return Some((
                EglData {
                    lib,
                    dpy,
                    surf,
                    ctx,
                    surf_w,
                    surf_h,
                },
                fns,
                gles,
            ));
        }
        None
    }
}

fn try_glx() -> Option<(GlxData, GpuFns)> {
    if std::env::var("DISPLAY").is_err() {
        return None;
    }
    let xlib = dlopen_any(&["libX11.so.6", "libX11.so"])?;
    let glxlib = dlopen_any(&["libGL.so.1", "libGL.so"])?;
    let x_open: PFN_XOpenDisplay = sym(&[xlib], "XOpenDisplay")?;
    let x_screen: PFN_XDefaultScreen = sym(&[xlib], "XDefaultScreen")?;
    let x_root: PFN_XRootWindow = sym(&[xlib], "XRootWindow")?;
    let x_win: PFN_XCreateSimpleWindow = sym(&[xlib], "XCreateSimpleWindow")?;
    let glx_visual: PFN_glXChooseVisual = sym(&[glxlib], "glXChooseVisual")?;
    let glx_ctx: PFN_glXCreateContext = sym(&[glxlib], "glXCreateContext")?;
    let glx_current: PFN_glXMakeCurrent = sym(&[glxlib], "glXMakeCurrent")?;

    let fns = GpuFns::load(&[glxlib])?;

    unsafe {
        let dpy = x_open(std::ptr::null());
        if dpy.is_null() {
            return None;
        }
        let screen = x_screen(dpy);
        let attribs: [i32; 11] = [
            GLX_RGBA,
            GLX_DOUBLEBUFFER,
            GLX_RED_SIZE,
            8,
            GLX_GREEN_SIZE,
            8,
            GLX_BLUE_SIZE,
            8,
            GLX_ALPHA_SIZE,
            8,
            GLX_NONE,
        ];
        let vis = glx_visual(dpy, screen, attribs.as_ptr());
        if vis.is_null() {
            return None;
        }
        let ctx = glx_ctx(dpy, vis, std::ptr::null_mut(), 1);
        if ctx.is_null() {
            return None;
        }
        // Unmapped window, sized generously so default-FB fallback rendering
        // (no FBO readback on some llvmpipe builds) still has room.
        let (win_w, win_h): (u32, u32) = (1920, 1200);
        let root = x_root(dpy, screen);
        let win = x_win(dpy, root, 0, 0, win_w, win_h, 0, 0, 0);
        if win == 0 {
            return None;
        }
        if glx_current(dpy, win, ctx) == 0 {
            return None;
        }
        Some((
            GlxData {
                xlib,
                glxlib,
                dpy,
                win,
                vis,
                ctx,
                win_w,
                win_h,
            },
            fns,
        ))
    }
}

impl GlContext {
    fn create() -> Option<GlContext> {
        if let Some((egl, fns, gles)) = try_egl() {
            let (dw, dh) = (egl.surf_w, egl.surf_h);
            return Some(GlContext {
                fns,
                is_gles: gles,
                default_w: dw,
                default_h: dh,
                egl: Some(egl),
                glx: None,
            });
        }
        let (glx, fns) = try_glx()?;
        let (dw, dh) = (glx.win_w, glx.win_h);
        Some(GlContext {
            fns,
            is_gles: false,
            default_w: dw,
            default_h: dh,
            egl: None,
            glx: Some(glx),
        })
    }
}

// ---------------------------------------------------------------------------
// Renderer
// ---------------------------------------------------------------------------

pub struct GpuRenderer {
    ctx: GlContext,
    prog: u32,
    loc_pos: u32,
    loc_uv: u32,
    loc_color: u32,
    loc_mode: i32,
    loc_tex: i32,
    white_tex: u32,
    bg_tex: u32,
    bg_hash: u64,
    bg_w: u32,
    bg_h: u32,
    atlas_tex: u32,
    atlas_w: u16,
    atlas_h: u16,
    uploaded: usize,
    use_fbo: bool,
    fbo: u32,
    fbo_tex: u32,
    fbo_w: u32,
    fbo_h: u32,
    vbo: u32,
}

// SAFETY: GpuRenderer owns raw GL/EGL/GLX handles that are not thread-safe,
// but the renderer is only ever used from the thread that created it (the
// compositor loop / the test). No interior sharing exists.
unsafe impl Send for GpuRenderer {}

fn fnv1a(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

const VERT_SRC: &str = "\
attribute vec2 a_pos;
attribute vec2 a_uv;
attribute vec4 a_color;
varying vec2 v_uv;
varying vec4 v_color;
void main() {
    gl_Position = vec4(a_pos, 0.0, 1.0);
    v_uv = a_uv;
    v_color = a_color;
}
";

// u_mode: 0 = background (sample texture RGBA directly),
//         1 = solid/glyph (v_color.rgb, v_color.a * texture alpha).
const FRAG_SRC: &str = "\
uniform sampler2D u_tex;
uniform float u_mode;
varying vec2 v_uv;
varying vec4 v_color;
void main() {
    vec4 t = texture2D(u_tex, v_uv);
    if (u_mode < 0.5) {
        gl_FragColor = t;
    } else {
        gl_FragColor = vec4(v_color.rgb, v_color.a * t.a);
    }
}
";

impl GpuRenderer {
    /// Create a GPU renderer by dlopen-loading EGL or GLX at runtime.
    pub fn new() -> Option<GpuRenderer> {
        let ctx = GlContext::create()?;
        let fns = ctx.fns;

        // Informational only: log which GL renderer we got.
        unsafe {
            if let Some(gs) = fns.glGetString {
                let s = gs(GL_RENDERER);
                if !s.is_null() {
                    let name = std::ffi::CStr::from_ptr(s as *const libc::c_char);
                    if let Ok(n) = name.to_str() {
                        eprintln!("lft: gpu: renderer = {n}");
                    }
                }
            }
        }

        let prog = compile_program(&fns, ctx.is_gles)?;
        let (loc_pos, loc_uv, loc_color, loc_mode, loc_tex) = unsafe {
            let ga = fns.glGetAttribLocation?;
            let gu = fns.glGetUniformLocation?;
            let a_pos = cstr_bytes(b"a_pos");
            let a_uv = cstr_bytes(b"a_uv");
            let a_color = cstr_bytes(b"a_color");
            let u_mode = cstr_bytes(b"u_mode");
            let u_tex = cstr_bytes(b"u_tex");
            let lp = ga(prog, a_pos.as_ptr());
            let lu = ga(prog, a_uv.as_ptr());
            let lc = ga(prog, a_color.as_ptr());
            let um = gu(prog, u_mode.as_ptr());
            let ut = gu(prog, u_tex.as_ptr());
            (lp, lu, lc, um, ut)
        };
        if loc_pos < 0 || loc_uv < 0 || loc_color < 0 || loc_mode < 0 || loc_tex < 0 {
            return None;
        }

        unsafe {
            (fns.glPixelStorei?)(GL_UNPACK_ALIGNMENT, 1);
            (fns.glUseProgram?)(prog);
            (fns.glUniform1i?)(loc_tex, 0); // sampler -> texture unit 0
        }

        let white_tex = make_1x1_white(&fns)?;
        let bg_tex = gen_tex(&fns)?;
        let atlas_tex = gen_tex(&fns)?;
        let vbo = {
            let mut v: u32 = 0;
            unsafe { (fns.glGenBuffers?)(1, &mut v) };
            if v == 0 {
                return None;
            }
            v
        };

        // Probe: can we render into AND read back from an offscreen FBO?
        // (Some llvmpipe builds reject glReadPixels on user FBOs with
        // GL_INVALID_OPERATION; then we render into the default framebuffer.)
        let mut renderer = GpuRenderer {
            ctx,
            prog,
            loc_pos: loc_pos as u32,
            loc_uv: loc_uv as u32,
            loc_color: loc_color as u32,
            loc_mode,
            loc_tex,
            white_tex,
            bg_tex,
            bg_hash: 0,
            bg_w: 0,
            bg_h: 0,
            atlas_tex,
            atlas_w: 0,
            atlas_h: 0,
            uploaded: 0,
            use_fbo: false,
            fbo: 0,
            fbo_tex: 0,
            fbo_w: 0,
            fbo_h: 0,
            vbo,
        };
        renderer.use_fbo = renderer.probe_fbo_readback();
        if !renderer.use_fbo {
            eprintln!("lft: gpu: FBO readback unavailable; using default framebuffer");
        }
        Some(renderer)
    }

    /// 8x8 clear + readback probe for FBO support. Restores FB binding to 0.
    fn probe_fbo_readback(&mut self) -> bool {
        if !self.ensure_fbo(8, 8) {
            return false;
        }
        let fns = self.ctx.fns;
        let ok = unsafe {
            let mut ok = false;
            if let (Some(bfb), Some(cc), Some(cl), Some(rp)) = (
                fns.glBindFramebuffer,
                fns.glClearColor,
                fns.glClear,
                fns.glReadPixels,
            ) {
                bfb(GL_FRAMEBUFFER, self.fbo);
                cc(1.0, 0.0, 0.0, 1.0);
                cl(GL_COLOR_BUFFER_BIT);
                let mut px = [9u8; 4];
                rp(
                    0,
                    0,
                    1,
                    1,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    px.as_mut_ptr() as *mut libc::c_void,
                );
                ok = px == [255, 0, 0, 255];
            }
            if let Some(bfb) = fns.glBindFramebuffer {
                bfb(GL_FRAMEBUFFER, 0);
            }
            // Release the probe FBO; a real one is (re)created lazily.
            if let (Some(del), Some(dt)) = (fns.glDeleteFramebuffers, fns.glDeleteTextures) {
                del(1, &self.fbo);
                dt(1, &self.fbo_tex);
            }
            self.fbo = 0;
            self.fbo_tex = 0;
            self.fbo_w = 0;
            self.fbo_h = 0;
            ok
        };
        ok
    }

    /// Rasterise `f` into `out` (XRGB u32, row 0 = top). Returns false when
    /// the frame cannot be rendered on the GPU (caller uses the CPU path).
    pub fn render(&mut self, f: &Frame, out: &mut [u32]) -> bool {
        let w = f.width;
        let h = f.height;
        if w == 0 || h == 0 {
            return true;
        }
        let n = (w * h) as usize;
        if out.len() < n {
            return false;
        }
        if f.bg_rgba.len() < n * 4 {
            return false;
        }
        // Without an FBO we can only draw into the fixed-size default FB.
        if !self.use_fbo && (w > self.ctx.default_w || h > self.ctx.default_h) {
            return false;
        }
        let fns = self.ctx.fns;

        // Validate glyph slots first (cheap CPU checks, no GL state touched).
        let atlas = match f.atlas.lock() {
            Ok(a) => a,
            Err(_) => return false,
        };
        for g in &f.glyphs {
            let slot = g.slot as usize;
            if slot >= atlas.entries.len() {
                return false; // unknown slot -> CPU fallback
            }
            let e = &atlas.entries[slot];
            if e.u as u32 + e.w as u32 > atlas.tex_w as u32
                || e.v as u32 + e.h as u32 > atlas.tex_h as u32
                || e.coverage.len() < e.w as usize * e.h as usize
            {
                return false;
            }
        }

        unsafe {
            fna!(fns, glUseProgram)(self.prog);
            fna!(fns, glEnable)(GL_BLEND);
            fna!(fns, glBlendFunc)(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
            fna!(fns, glViewport)(0, 0, w as i32, h as i32);
            fna!(fns, glClearColor)(0.0, 0.0, 0.0, 1.0);
            fna!(fns, glClear)(GL_COLOR_BUFFER_BIT);
            let eva = fna!(fns, glEnableVertexAttribArray);
            eva(self.loc_pos);
            eva(self.loc_uv);
            eva(self.loc_color);
        }

        // Bind the offscreen FBO (default framebuffer if unavailable).
        unsafe {
            let bfb = fna!(fns, glBindFramebuffer);
            if self.use_fbo && self.ensure_fbo(w, h) {
                bfb(GL_FRAMEBUFFER, self.fbo);
            } else {
                bfb(GL_FRAMEBUFFER, 0);
            }
        }

        // --- background (opaque, blending off) ------------------------------
        if !self.ensure_bg(f, w, h) {
            return false;
        }
        let mut verts = Vec::with_capacity(48);
        push_quad(
            &mut verts,
            w as f32,
            h as f32,
            0.0,
            0.0,
            w as f32,
            h as f32,
            0.0,
            0.0,
            1.0,
            1.0,
            [1.0, 1.0, 1.0, 1.0],
        );
        unsafe {
            fna!(fns, glDisable)(GL_BLEND);
        }
        if !self.draw_batch(&verts, self.bg_tex, 0.0) {
            return false;
        }
        unsafe {
            fna!(fns, glEnable)(GL_BLEND);
        }

        // --- solids (one draw call) -----------------------------------------
        if !f.solids.is_empty() {
            verts.clear();
            for s in &f.solids {
                if s.w == 0 || s.h == 0 {
                    continue;
                }
                let x0 = s.x as f32;
                let y0 = s.y as f32;
                let x1 = x0 + s.w as f32;
                let y1 = y0 + s.h as f32;
                push_quad(
                    &mut verts,
                    w as f32,
                    h as f32,
                    x0,
                    y0,
                    x1,
                    y1,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    color_to_vec(s.color, s.alpha),
                );
            }
            if !verts.is_empty() && !self.draw_batch(&verts, self.white_tex, 1.0) {
                return false;
            }
        }

        // --- glyphs (one draw call) -----------------------------------------
        if !f.glyphs.is_empty() {
            if atlas.tex_w == 0 || atlas.tex_h == 0 {
                return false;
            }
            if !self.ensure_atlas(&atlas) {
                return false;
            }
            let tw = atlas.tex_w as f32;
            let th = atlas.tex_h as f32;
            verts.clear();
            for g in &f.glyphs {
                let e = &atlas.entries[g.slot as usize];
                let x0 = g.x as f32;
                let y0 = g.y as f32;
                let x1 = x0 + g.w as f32;
                let y1 = y0 + g.h as f32;
                let u0 = e.u as f32 / tw;
                let v0 = e.v as f32 / th;
                let u1 = (e.u + e.w) as f32 / tw;
                let v1 = (e.v + e.h) as f32 / th;
                push_quad(
                    &mut verts,
                    w as f32,
                    h as f32,
                    x0,
                    y0,
                    x1,
                    y1,
                    u0,
                    v0,
                    u1,
                    v1,
                    color_to_vec(g.color, g.alpha),
                );
            }
            if !verts.is_empty() && !self.draw_batch(&verts, self.atlas_tex, 1.0) {
                return false;
            }
        }
        drop(atlas);

        // --- readback --------------------------------------------------------
        let mut px = vec![0u8; n * 4];
        unsafe {
            let rp = fna!(fns, glReadPixels);
            rp(
                0,
                0,
                w as i32,
                h as i32,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                px.as_mut_ptr() as *mut libc::c_void,
            );
        }
        let stride = w as usize;
        let rows = h as usize;
        // GL origin is bottom-left: flip rows so out row 0 is the TOP.
        for y in 0..rows {
            let src = (rows - 1 - y) * stride * 4;
            let dst = y * stride;
            for x in 0..stride {
                let o = src + x * 4;
                out[dst + x] =
                    ((px[o] as u32) << 16) | ((px[o + 1] as u32) << 8) | (px[o + 2] as u32);
            }
        }
        true
    }

    fn ensure_bg(&mut self, f: &Frame, w: u32, h: u32) -> bool {
        let fns = self.ctx.fns;
        let hash = fnv1a(&f.bg_rgba[..]);
        if self.bg_hash == hash && self.bg_w == w && self.bg_h == h {
            return true;
        }
        unsafe {
            let bt = fna!(fns, glBindTexture);
            let ti = fna!(fns, glTexImage2D);
            let tp = fna!(fns, glTexParameteri);
            bt(GL_TEXTURE_2D, self.bg_tex);
            ti(
                GL_TEXTURE_2D,
                0,
                GL_RGBA as i32,
                w as i32,
                h as i32,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                f.bg_rgba.as_ptr() as *const libc::c_void,
            );
            tp(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
            tp(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);
            tp(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32);
            tp(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32);
        }
        self.bg_hash = hash;
        self.bg_w = w;
        self.bg_h = h;
        true
    }

    fn ensure_atlas(&mut self, atlas: &GlyphAtlas) -> bool {
        let fns = self.ctx.fns;
        if self.atlas_w != atlas.tex_w || self.atlas_h != atlas.tex_h {
            // (Re)create the atlas texture.
            unsafe {
                let bt = fna!(fns, glBindTexture);
                let ti = fna!(fns, glTexImage2D);
                let tp = fna!(fns, glTexParameteri);
                bt(GL_TEXTURE_2D, self.atlas_tex);
                ti(
                    GL_TEXTURE_2D,
                    0,
                    GL_ALPHA as i32,
                    atlas.tex_w as i32,
                    atlas.tex_h as i32,
                    0,
                    GL_ALPHA,
                    GL_UNSIGNED_BYTE,
                    std::ptr::null(),
                );
                tp(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
                tp(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);
                tp(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32);
                tp(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32);
            }
            self.atlas_w = atlas.tex_w;
            self.atlas_h = atlas.tex_h;
            self.uploaded = 0;
        }
        // Incremental uploads for newly appended entries.
        while self.uploaded < atlas.entries.len() {
            let e = &atlas.entries[self.uploaded];
            unsafe {
                fna!(fns, glBindTexture)(GL_TEXTURE_2D, self.atlas_tex);
                fna!(fns, glTexSubImage2D)(
                    GL_TEXTURE_2D,
                    0,
                    e.u as i32,
                    e.v as i32,
                    e.w as i32,
                    e.h as i32,
                    GL_ALPHA,
                    GL_UNSIGNED_BYTE,
                    e.coverage.as_ptr() as *const libc::c_void,
                );
            }
            self.uploaded += 1;
        }
        true
    }

    fn ensure_fbo(&mut self, w: u32, h: u32) -> bool {
        let fns = self.ctx.fns;
        let Some(gen_fb) = fns.glGenFramebuffers else {
            return false; // no FBO support -> default framebuffer path
        };
        if self.fbo != 0 && self.fbo_w == w && self.fbo_h == h {
            return true;
        }
        let tex = match gen_tex(&fns) {
            Some(t) => t,
            None => return false,
        };
        unsafe {
            let bt = fna!(fns, glBindTexture);
            let ti = fna!(fns, glTexImage2D);
            let tp = fna!(fns, glTexParameteri);
            bt(GL_TEXTURE_2D, tex);
            ti(
                GL_TEXTURE_2D,
                0,
                GL_RGBA as i32,
                w as i32,
                h as i32,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                std::ptr::null(),
            );
            tp(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
            tp(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);
            tp(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32);
            tp(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32);

            let mut fb: u32 = 0;
            gen_fb(1, &mut fb);
            if fb == 0 {
                return false;
            }
            let bfb = fna!(fns, glBindFramebuffer);
            let fbt = fna!(fns, glFramebufferTexture2D);
            let chk = fna!(fns, glCheckFramebufferStatus);
            bfb(GL_FRAMEBUFFER, fb);
            fbt(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex, 0);
            if chk(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE {
                // Fall back to the default framebuffer.
                let del = fna!(fns, glDeleteFramebuffers);
                let dt = fna!(fns, glDeleteTextures);
                bfb(GL_FRAMEBUFFER, 0);
                del(1, &fb);
                dt(1, &tex);
                self.fbo = 0;
                self.fbo_w = 0;
                self.fbo_h = 0;
                return false;
            }
            self.fbo = fb;
            self.fbo_tex = tex;
            self.fbo_w = w;
            self.fbo_h = h;
        }
        true
    }

    fn draw_batch(&mut self, verts: &[f32], tex: u32, mode: f32) -> bool {
        let fns = self.ctx.fns;
        unsafe {
            let bt = fna!(fns, glBindTexture);
            let bb = fna!(fns, glBindBuffer);
            let bd = fna!(fns, glBufferData);
            let vap = fna!(fns, glVertexAttribPointer);
            let da = fna!(fns, glDrawArrays);
            if let Some(uf) = fns.glUniform1f {
                uf(self.loc_mode, mode);
            }
            bt(GL_TEXTURE_2D, tex);
            bb(GL_ARRAY_BUFFER, self.vbo);
            bd(
                GL_ARRAY_BUFFER,
                (verts.len() * std::mem::size_of::<f32>()) as isize,
                verts.as_ptr() as *const libc::c_void,
                GL_STATIC_DRAW,
            );
            vap(self.loc_pos, 2, GL_FLOAT, GL_FALSE, 32, std::ptr::null());
            vap(
                self.loc_uv,
                2,
                GL_FLOAT,
                GL_FALSE,
                32,
                8 as *const libc::c_void,
            );
            vap(
                self.loc_color,
                4,
                GL_FLOAT,
                GL_FALSE,
                32,
                16 as *const libc::c_void,
            );
            da(GL_TRIANGLES, 0, (verts.len() / 8) as i32);
        }
        true
    }
}

// ---------------------------------------------------------------------------
// GL helpers
// ---------------------------------------------------------------------------

fn cstr_bytes(b: &[u8]) -> Vec<u8> {
    let mut v = b.to_vec();
    v.push(0);
    v
}

fn color_to_vec(color: u32, alpha: u8) -> [f32; 4] {
    [
        ((color >> 16) & 0xff) as f32 / 255.0,
        ((color >> 8) & 0xff) as f32 / 255.0,
        (color & 0xff) as f32 / 255.0,
        alpha as f32 / 255.0,
    ]
}

/// Build clip-space vertices for a screen-space quad (y down) plus UVs.
/// Row 0 of the output must be the TOP of the screen, so screen y is flipped:
/// clip_y = 1 - 2*y/h. Texture v grows downward together with screen y, so the
/// bg texture (uploaded top-down) lands with its row 0 at the top row.
#[allow(clippy::too_many_arguments)]
fn push_quad(
    v: &mut Vec<f32>,
    sw: f32,
    sh: f32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    u0: f32,
    v0: f32,
    u1: f32,
    v1: f32,
    c: [f32; 4],
) {
    let cx0 = 2.0 * x0 / sw - 1.0;
    let cx1 = 2.0 * x1 / sw - 1.0;
    let cy0 = 1.0 - 2.0 * y0 / sh; // top edge -> clip +1 side
    let cy1 = 1.0 - 2.0 * y1 / sh; // bottom edge -> clip -1 side
                                   // Two triangles: (tl, tr, bl) and (bl, tr, br).
    for (px, py, u, vv) in [
        (cx0, cy0, u0, v0),
        (cx1, cy0, u1, v0),
        (cx0, cy1, u0, v1),
        (cx0, cy1, u0, v1),
        (cx1, cy0, u1, v0),
        (cx1, cy1, u1, v1),
    ] {
        v.push(px);
        v.push(py);
        v.push(u);
        v.push(vv);
        v.extend_from_slice(&c);
    }
}

fn gen_tex(fns: &GpuFns) -> Option<u32> {
    let mut t: u32 = 0;
    unsafe { (fns.glGenTextures?)(1, &mut t) };
    if t == 0 {
        None
    } else {
        Some(t)
    }
}

fn make_1x1_white(fns: &GpuFns) -> Option<u32> {
    let t = gen_tex(&fns)?;
    let data: [u8; 4] = [0xff, 0xff, 0xff, 0xff];
    unsafe {
        let bt = fns.glBindTexture?;
        let ti = fns.glTexImage2D?;
        let tp = fns.glTexParameteri?;
        bt(GL_TEXTURE_2D, t);
        ti(
            GL_TEXTURE_2D,
            0,
            GL_RGBA as i32,
            1,
            1,
            0,
            GL_RGBA,
            GL_UNSIGNED_BYTE,
            data.as_ptr() as *const libc::c_void,
        );
        tp(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
        tp(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);
        tp(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32);
        tp(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32);
    }
    Some(t)
}

fn compile_program(fns: &GpuFns, is_gles: bool) -> Option<u32> {
    // Both shader variants are kept; the precision prologue is prepended only
    // on the GLES path (GLSL ES requires an explicit float precision).
    let mut frag = String::from(FRAG_SRC);
    if is_gles {
        frag = format!("precision mediump float;\n{frag}");
    }
    let vert = String::from(VERT_SRC);

    let vs = compile_shader(fns, GL_VERTEX_SHADER, vert.as_bytes())?;
    let fs = compile_shader(fns, GL_FRAGMENT_SHADER, frag.as_bytes())?;
    unsafe {
        let cp = (fns.glCreateProgram?)();
        (fns.glAttachShader?)(cp, vs);
        (fns.glAttachShader?)(cp, fs);
        (fns.glLinkProgram?)(cp);
        let mut ok: i32 = 0;
        (fns.glGetProgramiv?)(cp, GL_LINK_STATUS, &mut ok);
        if ok == 0 {
            eprintln!("lft: gpu: program link failed");
            return None;
        }
        Some(cp)
    }
}

fn compile_shader(fns: &GpuFns, kind: u32, src: &[u8]) -> Option<u32> {
    unsafe {
        let cs = fns.glCreateShader?;
        let ss = fns.glShaderSource?;
        let comp = fns.glCompileShader?;
        let gi = fns.glGetShaderiv?;
        let s = cs(kind);
        if s == 0 {
            return None;
        }
        let mut src_ptr: [*const u8; 1] = [src.as_ptr()];
        let len: [i32; 1] = [src.len() as i32];
        // Classic glShaderSource signature: (u32, i32, *const *const u8, *const i32)
        ss(s, 1, src_ptr.as_mut_ptr() as *const *const u8, len.as_ptr());
        comp(s);
        let mut ok: i32 = 0;
        gi(s, GL_COMPILE_STATUS, &mut ok);
        if ok == 0 {
            if let Some(log_fn) = fns.glGetShaderInfoLog {
                let mut buf = [0u8; 512];
                let mut n: i32 = 0;
                log_fn(s, 512, &mut n, buf.as_mut_ptr());
                let m = n.max(0) as usize;
                let msg = String::from_utf8_lossy(&buf[..m.min(buf.len())]);
                eprintln!("lft: gpu: shader compile failed: {msg}");
            }
            return None;
        }
        Some(s)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fb::blend;
    use crate::frame::{GlyphAtlas, GlyphQuad, SolidQuad};

    /// CPU reference rasteriser: bg -> solids -> glyphs, same order as GPU.
    fn cpu_render(f: &Frame, out: &mut [u32]) {
        let w = f.width as usize;
        let h = f.height as usize;
        let atlas = f.atlas.lock().unwrap();
        for y in 0..h {
            for x in 0..w {
                let i = y * w + x;
                let bg = &f.bg_rgba[i * 4..i * 4 + 4];
                let mut px = ((bg[0] as u32) << 16) | ((bg[1] as u32) << 8) | (bg[2] as u32);
                for s in &f.solids {
                    let (sx, sy) = (s.x as usize, s.y as usize);
                    let (sw, sh) = (s.w as usize, s.h as usize);
                    if x >= sx && y >= sy && x < sx + sw && y < sy + sh {
                        px = blend(px, s.color, s.alpha as u32);
                    }
                }
                for g in &f.glyphs {
                    let (gx, gy) = (g.x as isize, g.y as isize);
                    let (gw, gh) = (g.w as usize, g.h as usize);
                    let dx = x as isize - gx;
                    let dy = y as isize - gy;
                    if dx >= 0 && dy >= 0 && (dx as usize) < gw && (dy as usize) < gh {
                        let e = &atlas.entries[g.slot as usize];
                        let cov = e.coverage[dy as usize * e.w as usize + dx as usize] as u32;
                        let a = cov * g.alpha as u32 / 255;
                        px = blend(px, g.color, a);
                    }
                }
                out[i] = px;
            }
        }
    }

    fn save_png(path: &str, w: u32, h: u32, buf: &[u32]) {
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for &p in buf {
            rgb.push(((p >> 16) & 0xff) as u8);
            rgb.push(((p >> 8) & 0xff) as u8);
            rgb.push((p & 0xff) as u8);
        }
        image::save_buffer(path, &rgb, w, h, image::ColorType::Rgb8).expect("png save");
    }

    fn build_frame() -> Frame {
        let w: u32 = 256;
        let h: u32 = 128;
        let mut bg_rgba = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                let r = 255u32 - (x * 255) / (w - 1);
                let b = (x * 255) / (w - 1);
                bg_rgba.push(r as u8);
                bg_rgba.push(0);
                bg_rgba.push(b as u8);
                bg_rgba.push(255);
            }
        }

        let solids = vec![
            SolidQuad {
                x: 0,
                y: 0,
                w: 60,
                h: 60,
                color: 0x00FF00,
                alpha: 255,
            },
            SolidQuad {
                x: 100,
                y: 30,
                w: 50,
                h: 40,
                color: 0xFF00FF,
                alpha: 128,
            },
            SolidQuad {
                x: 180,
                y: 60,
                w: 60,
                h: 60,
                color: 0x00FFFF,
                alpha: 255,
            },
        ];

        let mut atlas = GlyphAtlas::new(64, 64);
        // Glyph 0: full 8x16 square.
        let g0 = vec![255u8; 8 * 16];
        // Glyph 1: 8x16 diagonal with a soft trailing column.
        let mut g1 = vec![0u8; 8 * 16];
        for row in 0..16usize {
            let col = row * 8 / 16;
            g1[row * 8 + col] = 255;
            if col + 1 < 8 {
                g1[row * 8 + col + 1] = 180;
            }
        }
        let slot0 = atlas.push(8, 16, g0).expect("atlas slot 0");
        let slot1 = atlas.push(8, 16, g1).expect("atlas slot 1");

        let glyphs = vec![
            GlyphQuad {
                x: 40,
                y: 40,
                w: 8,
                h: 16,
                slot: slot0,
                color: 0x000000,
                alpha: 255,
                bold: false,
            },
            GlyphQuad {
                x: 120,
                y: 80,
                w: 8,
                h: 16,
                slot: slot1,
                color: 0xFFFFFF,
                alpha: 200,
                bold: false,
            },
        ];

        Frame {
            width: w,
            height: h,
            bg_rgba: std::sync::Arc::new(bg_rgba),
            bg_xrgb: std::sync::Arc::new(Vec::new()),
            solids,
            glyphs,
            images: Vec::new(),
            atlas: std::sync::Arc::new(std::sync::Mutex::new(atlas)),
        }
    }

    #[test]
    fn gpu_matches_cpu_reference() {
        // Start Xvfb if no display is available (sandbox/CI convenience).
        let mut spawned = false;
        if std::env::var("DISPLAY").is_err() {
            std::env::set_var("DISPLAY", ":99");
            spawned = std::process::Command::new("Xvfb")
                .args([":99", "-screen0", "1280x800x24"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .is_ok();
            if spawned {
                std::thread::sleep(std::time::Duration::from_millis(400));
            }
        }

        let mut r = match GpuRenderer::new() {
            Some(r) => r,
            None => {
                if spawned {
                    // Xvfb may still be starting up; retry a few times.
                    let mut found = None;
                    for _ in 0..10 {
                        std::thread::sleep(std::time::Duration::from_millis(300));
                        if let Some(r) = GpuRenderer::new() {
                            found = Some(r);
                            break;
                        }
                    }
                    match found {
                        Some(r) => r,
                        None => {
                            eprintln!("WARNING: no GPU context available; skipping GPU test");
                            return;
                        }
                    }
                } else {
                    eprintln!("WARNING: no GPU context available; skipping GPU test");
                    return;
                }
            }
        };

        let f = build_frame();
        let (w, h) = (f.width, f.height);
        let (wu, hu) = (w as usize, h as usize);

        let mut gpu_out = vec![0u32; wu * hu];
        assert!(r.render(&f, &mut gpu_out), "GPU render returned false");

        let mut cpu_out = vec![0u32; wu * hu];
        cpu_render(&f, &mut cpu_out);

        // Orientation checks: row 0 must be the TOP of the screen.
        let tl = gpu_out[0];
        assert_eq!(
            tl, 0x00FF00,
            "top-left must be the green solid, got {tl:08x}"
        );
        let br = gpu_out[(hu - 1) * wu + (wu - 1)];
        assert!(
            br & 0xff >= 247,
            "bottom-right must be blue-ish, got {br:08x}"
        );
        assert!(
            ((br >> 16) & 0xff) <= 8,
            "bottom-right must not be red, got {br:08x}"
        );

        // Per-pixel diff against the CPU reference.
        let mut max_diff: u32 = 0;
        let mut worst = 0usize;
        for i in 0..wu * hu {
            let g = gpu_out[i];
            let c = cpu_out[i];
            let d = (g >> 16)
                .abs_diff(c >> 16)
                .max(((g >> 8) & 0xff).abs_diff((c >> 8) & 0xff))
                .max((g & 0xff).abs_diff(c & 0xff));
            if d > max_diff {
                max_diff = d;
                worst = i;
            }
        }
        eprintln!(
            "max per-channel diff = {max_diff} at pixel ({}, {})",
            worst % wu,
            worst / wu
        );
        assert!(
            max_diff <= 8,
            "GPU/CPU mismatch: max diff {max_diff} at ({}, {}) gpu={:08x} cpu={:08x}",
            worst % wu,
            worst / wu,
            gpu_out[worst],
            cpu_out[worst]
        );

        save_png("/tmp/gpu_out.png", w, h, &gpu_out);
        save_png("/tmp/cpu_out.png", w, h, &cpu_out);
        eprintln!("saved /tmp/gpu_out.png and /tmp/cpu_out.png ({w}x{h})");
    }

    #[test]
    fn gpu_helpers_sanity() {
        // Pure-helper self checks (no GL context needed).
        assert!(find_sub(
            b"EGL_KHR_surfaceless_context abc",
            b"EGL_KHR_surfaceless_context"
        ));
        assert!(!find_sub(b"nothing", b"missing"));
        assert_eq!(fnv1a(b""), 0xcbf29ce484222325);
        assert_eq!(
            color_to_vec(0x8040FF, 255),
            [128.0 / 255.0, 64.0 / 255.0, 1.0, 1.0]
        );

        // Orientation: top-left of a screen quad maps to clip (-1, +1).
        let mut v = Vec::new();
        push_quad(
            &mut v, 100.0, 50.0, 0.0, 0.0, 100.0, 50.0, 0.0, 0.0, 1.0, 1.0, [1.0; 4],
        );
        assert!((v[0] + 1.0).abs() < 1e-6 && (v[1] - 1.0).abs() < 1e-6);
        // Screen bottom (y=50) maps to clip y = -1.
        assert!((v[3 * 8 + 1] + 1.0).abs() < 1e-6 && (v[5 * 8 + 1] + 1.0).abs() < 1e-6);
        // UV at the top vertex must be v0 (texture row 0 = top).
        assert!((v[2] - 0.0).abs() < 1e-6 && (v[3] - 0.0).abs() < 1e-6);
    }
}
