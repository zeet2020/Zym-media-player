//! GPU rendering: mpv's GPU renderer (scalers, dithering, HDR tone mapping) draws into an
//! offscreen framebuffer on a hidden OpenGL context, and the frame is read back into the same BGRA
//! buffer the software renderer fills. The rest of the pipeline is unchanged.
//! Context: EGL without a window on Linux, WGL on a hidden 1x1 window on Windows.

use std::ffi::{CStr, c_char, c_void};

use glow::HasContext;
use libmpv2_sys::*;

pub struct Gl {
    gl: glow::Context,
    fbo: glow::Framebuffer,
    tex: glow::Texture,
    size: (i32, i32),
    ctx: Box<ctx::Ctx>, // boxed: mpv keeps a pointer to it for get_proc_address; dropped last
}

unsafe extern "C" fn get_proc_address(ctx: *mut c_void, name: *const c_char) -> *mut c_void {
    let ctx = unsafe { &*(ctx as *const ctx::Ctx) };
    ctx.proc_address(unsafe { CStr::from_ptr(name) }) as *mut c_void
}

impl Gl {
    /// Create the context and make it current on the calling thread (the render thread).
    pub fn new() -> Result<Gl, String> {
        let ctx = Box::new(ctx::Ctx::new()?);
        let gl = unsafe { glow::Context::from_loader_function_cstr(|n| ctx.proc_address(n)) };
        // Framebuffer objects need 3.0. Without a GPU driver (VM, remote desktop) Windows offers
        // only OpenGL 1.1: fall back to software rather than call functions that aren't there.
        let version = gl.version();
        if version.major < 3 {
            return Err(format!("OpenGL {}.{} (3.0 needed): {}", version.major, version.minor, unsafe { gl.get_parameter_string(glow::RENDERER) }));
        }
        let (fbo, tex) = unsafe { (gl.create_framebuffer()?, gl.create_texture()?) };
        Ok(Gl { gl, fbo, tex, size: (0, 0), ctx })
    }

    /// "GPU name / GL version", for the log.
    pub fn describe(&self) -> String {
        unsafe { format!("{} / {}", self.gl.get_parameter_string(glow::RENDERER), self.gl.get_parameter_string(glow::VERSION)) }
    }

    /// The GPU's name ("NVIDIA GeForce GTX 970/PCIe/SSE2" -> "NVIDIA GeForce GTX 970").
    pub fn gpu_name(&self) -> String {
        let r = unsafe { self.gl.get_parameter_string(glow::RENDERER) };
        r.split('/').next().unwrap_or(&r).trim().to_string()
    }

    /// mpv render context on this GL context (current on the calling thread).
    pub fn create_mpv_context(&self, mpv: *mut mpv_handle) -> Result<*mut mpv_render_context, i32> {
        unsafe {
            let mut api = *MPV_RENDER_API_TYPE_OPENGL;
            let mut init = mpv_opengl_init_params {
                get_proc_address: Some(get_proc_address),
                get_proc_address_ctx: &*self.ctx as *const ctx::Ctx as *mut c_void,
            };
            let mut params = [
                mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_API_TYPE, data: api.as_mut_ptr() as *mut c_void },
                mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_OPENGL_INIT_PARAMS, data: &mut init as *mut _ as *mut c_void },
                mpv_render_param { type_: 0, data: std::ptr::null_mut() },
            ];
            let mut rctx = std::ptr::null_mut();
            let r = mpv_render_context_create(&mut rctx, mpv, params.as_mut_ptr());
            if r < 0 { Err(r) } else { Ok(rctx) }
        }
    }

    /// Render the current frame at w x h and read it back into `buf` (BGRA, top row first).
    pub fn render(&mut self, rctx: *mut mpv_render_context, w: i32, h: i32, buf: &mut [u8]) -> i32 {
        unsafe {
            let gl = &self.gl;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbo));
            if self.size != (w, h) {
                gl.bind_texture(glow::TEXTURE_2D, Some(self.tex));
                gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA8 as i32, w, h, 0, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(None));
                gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(self.tex), 0);
                self.size = (w, h);
            }
            let mut fbo = mpv_opengl_fbo { fbo: self.fbo.0.get() as i32, w, h, internal_format: glow::RGBA8 as i32 };
            // GL's origin is bottom-left and read_pixels returns bottom row first: mpv's unflipped
            // output puts the image's top row first in memory.
            let mut flip: i32 = 0;
            let mut params = [
                mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_OPENGL_FBO, data: &mut fbo as *mut _ as *mut c_void },
                mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_FLIP_Y, data: &mut flip as *mut _ as *mut c_void },
                mpv_render_param { type_: 0, data: std::ptr::null_mut() },
            ];
            let r = mpv_render_context_render(rctx, params.as_mut_ptr());
            if r >= 0 {
                // ponytail: synchronous read-back (~8% of a core at 4K60, measured; mostly mpv's own
                // work, not waiting). Async PBO read-back saved too little to be worth a frame of delay.
                // mpv leaves framebuffer 0 bound, and a windowless context has none: read ours.
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.fbo));
                gl.read_pixels(0, 0, w, h, glow::BGRA, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(Some(buf)));
            }
            r
        }
    }
}

impl Drop for Gl {
    fn drop(&mut self) {
        unsafe {
            self.gl.delete_framebuffer(self.fbo);
            self.gl.delete_texture(self.tex);
        }
        // ctx drops after this: releases and destroys the context
    }
}

#[cfg(target_os = "linux")]
mod ctx {
    use std::ffi::{CStr, c_void};

    use khronos_egl as egl;

    type Egl = egl::DynamicInstance<egl::EGL1_5>;

    const PLATFORM_SURFACELESS_MESA: egl::Enum = 0x31DD;

    pub struct Ctx {
        egl: Egl,
        display: egl::Display,
        context: egl::Context,
        surface: Option<egl::Surface>,
    }

    impl Ctx {
        pub fn new() -> Result<Ctx, String> {
            let egl = unsafe { Egl::load_required_from_filename("libEGL.so.1") }.map_err(|e| format!("libEGL: {e}"))?;
            // Surfaceless (Mesa) needs no window system; otherwise the default display (NVIDIA, X11/Wayland).
            let display = unsafe { egl.get_platform_display(PLATFORM_SURFACELESS_MESA, egl::DEFAULT_DISPLAY, &[egl::ATTRIB_NONE]) }
                .ok()
                .filter(|d| egl.initialize(*d).is_ok())
                .or_else(|| unsafe { egl.get_display(egl::DEFAULT_DISPLAY) }.filter(|d| egl.initialize(*d).is_ok()))
                .ok_or("no EGL display")?;
            egl.bind_api(egl::OPENGL_API).map_err(|e| format!("bind_api: {e}"))?;
            let attrs = [egl::SURFACE_TYPE, egl::PBUFFER_BIT, egl::RENDERABLE_TYPE, egl::OPENGL_BIT, egl::RED_SIZE, 8, egl::GREEN_SIZE, 8, egl::BLUE_SIZE, 8, egl::NONE];
            let config = egl.choose_first_config(display, &attrs).map_err(|e| format!("config: {e}"))?.ok_or("no EGL config")?;
            let context = egl.create_context(display, config, None, &[egl::NONE]).map_err(|e| format!("context: {e}"))?;
            // Surfaceless if the driver allows it (EGL_KHR_surfaceless_context), else a 1x1 pbuffer.
            let surface = if egl.make_current(display, None, None, Some(context)).is_ok() {
                None
            } else {
                let s = egl.create_pbuffer_surface(display, config, &[egl::WIDTH, 1, egl::HEIGHT, 1, egl::NONE]).map_err(|e| format!("pbuffer: {e}"))?;
                egl.make_current(display, Some(s), Some(s), Some(context)).map_err(|e| format!("make_current: {e}"))?;
                Some(s)
            };
            Ok(Ctx { egl, display, context, surface })
        }

        pub fn proc_address(&self, name: &CStr) -> *const c_void {
            self.egl.get_proc_address(name.to_str().unwrap_or("")).map_or(std::ptr::null(), |f| f as *const c_void)
        }
    }

    impl Drop for Ctx {
        fn drop(&mut self) {
            self.egl.make_current(self.display, None, None, None).ok();
            self.egl.destroy_context(self.display, self.context).ok();
            if let Some(s) = self.surface {
                self.egl.destroy_surface(self.display, s).ok();
            }
        }
    }
}

#[cfg(windows)]
mod ctx {
    use std::ffi::{CStr, c_void};

    use windows_sys::Win32::Foundation::{HMODULE, HWND};
    use windows_sys::Win32::Graphics::Gdi::{GetDC, HDC, ReleaseDC};
    use windows_sys::Win32::Graphics::OpenGL::{
        ChoosePixelFormat, HGLRC, PFD_DOUBLEBUFFER, PFD_DRAW_TO_WINDOW, PFD_MAIN_PLANE, PFD_SUPPORT_OPENGL, PFD_TYPE_RGBA,
        PIXELFORMATDESCRIPTOR, SetPixelFormat, wglCreateContext, wglDeleteContext, wglGetProcAddress, wglMakeCurrent,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryA};
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_POPUP};

    pub struct Ctx {
        hwnd: HWND,
        hdc: HDC,
        hglrc: HGLRC,
        opengl32: HMODULE,
    }

    impl Ctx {
        pub fn new() -> Result<Ctx, String> {
            unsafe {
                // WGL needs a pixel format on a window's device context: a hidden 1x1 popup owns one.
                let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
                let hwnd = CreateWindowExW(0, class.as_ptr(), std::ptr::null(), WS_POPUP, 0, 0, 1, 1, std::ptr::null_mut(), std::ptr::null_mut(), GetModuleHandleW(std::ptr::null()), std::ptr::null());
                if hwnd.is_null() {
                    return Err("CreateWindowEx failed".into());
                }
                let hdc = GetDC(hwnd);
                let mut ctx = Ctx { hwnd, hdc, hglrc: std::ptr::null_mut(), opengl32: std::ptr::null_mut() }; // Drop cleans up on error
                let pfd = PIXELFORMATDESCRIPTOR {
                    nSize: size_of::<PIXELFORMATDESCRIPTOR>() as u16,
                    nVersion: 1,
                    dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
                    iPixelType: PFD_TYPE_RGBA,
                    cColorBits: 32,
                    iLayerType: PFD_MAIN_PLANE as u8,
                    ..std::mem::zeroed()
                };
                let format = ChoosePixelFormat(hdc, &pfd);
                if format == 0 || SetPixelFormat(hdc, format, &pfd) == 0 {
                    return Err("no OpenGL pixel format".into());
                }
                ctx.hglrc = wglCreateContext(hdc);
                if ctx.hglrc.is_null() || wglMakeCurrent(hdc, ctx.hglrc) == 0 {
                    return Err("wglCreateContext failed".into());
                }
                ctx.opengl32 = LoadLibraryA(c"opengl32.dll".as_ptr() as *const u8);
                Ok(ctx)
            }
        }

        pub fn proc_address(&self, name: &CStr) -> *const c_void {
            unsafe {
                // wglGetProcAddress returns null (or 1, 2, 3, -1 on some drivers) for OpenGL 1.1
                // functions; those come from opengl32.dll itself.
                let p = wglGetProcAddress(name.as_ptr() as *const u8).map_or(0, |f| f as usize as isize);
                if !matches!(p, 0 | 1 | 2 | 3 | -1) {
                    return p as *const c_void;
                }
                GetProcAddress(self.opengl32, name.as_ptr() as *const u8).map_or(std::ptr::null(), |f| f as *const c_void)
            }
        }
    }

    impl Drop for Ctx {
        fn drop(&mut self) {
            unsafe {
                if !self.hglrc.is_null() {
                    wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
                    wglDeleteContext(self.hglrc);
                }
                ReleaseDC(self.hwnd, self.hdc);
                DestroyWindow(self.hwnd);
            }
        }
    }
}
