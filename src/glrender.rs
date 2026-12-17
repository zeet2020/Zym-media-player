//! GPU rendering: mpv's GPU renderer (scalers, dithering, HDR tone mapping) draws into an
//! offscreen framebuffer on a hidden OpenGL context, and the frame is read back into the same BGRA
//! buffer the software renderer fills. The rest of the pipeline is unchanged.
//! Context: EGL without a window on Linux, WGL on a hidden 1x1 window on Windows. OpenGL emulated
//! on the CPU (llvmpipe in VMs) is refused: mpv's GPU renderer there costs ~20x the software one.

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

/// OpenGL implemented on the CPU. mpv's GPU renderer on it: 1590% CPU at 1080p30 vs 70% for the
/// software renderer (measured, llvmpipe on 16 threads).
fn is_software(renderer: &str) -> bool {
    let r = renderer.to_ascii_lowercase();
    ["llvmpipe", "softpipe", "swrast", "software rasterizer", "gdi generic"].iter().any(|s| r.contains(s))
}

impl Gl {
    /// The first usable hardware context, made current on the calling thread (the render thread).
    pub fn new() -> Result<Gl, String> {
        let mut skipped = Vec::new();
        for (what, open) in ctx::ATTEMPTS {
            match open().and_then(Gl::on) {
                Ok(gl) => {
                    for why in &skipped {
                        crate::log::info("render", &format!("skipped {why}"));
                    }
                    return Ok(gl);
                }
                Err(e) => skipped.push(format!("{what}: {e}")),
            }
        }
        Err(skipped.join("; "))
    }

    fn on(ctx: ctx::Ctx) -> Result<Gl, String> {
        let ctx = Box::new(ctx);
        let gl = unsafe { glow::Context::from_loader_function_cstr(|n| ctx.proc_address(n)) };
        let renderer = unsafe { gl.get_parameter_string(glow::RENDERER) };
        // Framebuffer objects need 3.0. Without a GPU driver (VM, remote desktop) Windows offers
        // only OpenGL 1.1: fall back to software rather than call functions that aren't there.
        let version = gl.version();
        if version.major < 3 {
            return Err(format!("{renderer}: OpenGL {}.{}, 3.0 needed", version.major, version.minor));
        }
        if is_software(&renderer) {
            return Err(format!("{renderer}: emulated on the CPU"));
        }
        let (fbo, tex) = unsafe { (gl.create_framebuffer()?, gl.create_texture()?) };
        Ok(Gl { gl, fbo, tex, size: (0, 0), ctx })
    }

    /// "GPU name / GL version", for the log.
    pub fn describe(&self) -> String {
        unsafe { format!("{} / {}", self.gl.get_parameter_string(glow::RENDERER), self.gl.get_parameter_string(glow::VERSION)) }
    }

    /// Made by NVIDIA (GL_VENDOR "NVIDIA Corporation"; the renderer name may not say, e.g. Quadro).
    pub fn is_nvidia(&self) -> bool {
        unsafe { self.gl.get_parameter_string(glow::VENDOR) }.contains("NVIDIA")
    }

    /// For the log: the render node mpv's VAAPI zero-copy decoding uses, if any.
    pub fn render_node(&self) -> Option<&str> {
        self.ctx.render_node()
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
            let mut params = vec![
                mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_API_TYPE, data: api.as_mut_ptr() as *mut c_void },
                mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_OPENGL_INIT_PARAMS, data: &mut init as *mut _ as *mut c_void },
            ];
            // VAAPI zero-copy (Intel/AMD on Linux). NVIDIA decodes with nvdec, so leave libva alone.
            if !self.is_nvidia() {
                params.extend(self.ctx.display_param());
            }
            params.push(mpv_render_param { type_: 0, data: std::ptr::null_mut() });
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
    use std::ffi::{CStr, c_char, c_void};
    use std::os::fd::AsRawFd;

    use khronos_egl as egl;
    use libmpv2_sys::*;

    type Egl = egl::DynamicInstance<egl::EGL1_5>;
    type QueryDevices = unsafe extern "system" fn(egl::Int, *mut *mut c_void, *mut egl::Int) -> egl::Boolean;
    type QueryDisplayAttrib = unsafe extern "system" fn(*mut c_void, egl::Int, *mut isize) -> egl::Boolean;
    type QueryDeviceString = unsafe extern "system" fn(*mut c_void, egl::Int) -> *const c_char;

    const PLATFORM_SURFACELESS_MESA: egl::Enum = 0x31DD;
    const PLATFORM_DEVICE_EXT: egl::Enum = 0x313F;
    const DEVICE_EXT: egl::Int = 0x322C;
    const DRM_DEVICE_FILE_EXT: egl::Int = 0x3233;
    const DRM_RENDER_NODE_FILE_EXT: egl::Int = 0x3377;

    /// 1. The boot VGA GPU: the one the firmware uses for the screen, the integrated one in a laptop
    ///    that also has an NVIDIA GPU (which then stays asleep). NVIDIA's driver also answers
    ///    "surfaceless" and is asked first, so without this a hybrid laptop renders on NVIDIA.
    /// 2. Surfaceless (Mesa: Intel/AMD, no window system needed; NVIDIA answers it too).
    /// 3. The default display (X11/Wayland): if surfaceless only got llvmpipe, this may still
    ///    have the hardware.
    pub const ATTEMPTS: [(&str, fn() -> Result<Ctx, String>); 3] =
        [("EGL boot GPU", boot_gpu), ("EGL surfaceless", surfaceless), ("EGL default display", default_display)];

    fn load() -> Result<Egl, String> {
        unsafe { Egl::load_required_from_filename("libEGL.so.1") }.map_err(|e| format!("libEGL: {e}"))
    }

    fn boot_gpu() -> Result<Ctx, String> {
        if std::env::var_os("DRI_PRIME").is_some() || std::env::var_os("__NV_PRIME_RENDER_OFFLOAD").is_some() {
            return Err("not used: DRI_PRIME / __NV_PRIME_RENDER_OFFLOAD picks the GPU".into());
        }
        let egl = load()?;
        let device = boot_vga_device(&egl).ok_or("no boot VGA GPU among the EGL devices")?;
        let display = unsafe { egl.get_platform_display(PLATFORM_DEVICE_EXT, device, &[egl::ATTRIB_NONE]) }.map_err(|e| format!("display: {e}"))?;
        Ctx::on(egl, display)
    }

    fn surfaceless() -> Result<Ctx, String> {
        let egl = load()?;
        let display = unsafe { egl.get_platform_display(PLATFORM_SURFACELESS_MESA, egl::DEFAULT_DISPLAY, &[egl::ATTRIB_NONE]) }.map_err(|e| format!("display: {e}"))?;
        Ctx::on(egl, display)
    }

    fn default_display() -> Result<Ctx, String> {
        let egl = load()?;
        let display = unsafe { egl.get_display(egl::DEFAULT_DISPLAY) }.ok_or("no display")?;
        Ctx::on(egl, display)
    }

    fn has_client_ext(egl: &Egl, name: &str) -> bool {
        egl.query_string(None, egl::EXTENSIONS).is_ok_and(|e| e.to_string_lossy().split(' ').any(|x| x == name))
    }

    fn device_string(egl: &Egl, device: *mut c_void, name: egl::Int) -> Option<String> {
        let query: QueryDeviceString = unsafe { std::mem::transmute(egl.get_proc_address("eglQueryDeviceStringEXT")?) };
        let p = unsafe { query(device, name) };
        (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
    }

    /// The EGL device whose DRM node is the boot VGA GPU (sysfs boot_vga = 1).
    fn boot_vga_device(egl: &Egl) -> Option<*mut c_void> {
        if !has_client_ext(egl, "EGL_EXT_device_enumeration") || !has_client_ext(egl, "EGL_EXT_platform_device") {
            return None;
        }
        let query: QueryDevices = unsafe { std::mem::transmute(egl.get_proc_address("eglQueryDevicesEXT")?) };
        let mut devices = [std::ptr::null_mut(); 16];
        let mut n = 0;
        if unsafe { query(devices.len() as egl::Int, devices.as_mut_ptr(), &mut n) } != egl::TRUE {
            return None;
        }
        devices.into_iter().take(n.max(0) as usize).find(|&d| {
            // Software devices (llvmpipe) have no DRM node and drop out here.
            device_string(egl, d, DRM_DEVICE_FILE_EXT)
                .and_then(|card| std::fs::read_to_string(format!("/sys/class/drm/{}/device/boot_vga", card.rsplit('/').next()?)).ok())
                .is_some_and(|v| v.trim() == "1")
        })
    }

    pub struct Ctx {
        egl: Egl,
        display: egl::Display,
        context: egl::Context,
        surface: Option<egl::Surface>,
        /// The GPU's DRM render node, open while mpv may use it (VAAPI zero-copy).
        node: Option<(String, std::fs::File)>,
        drm: mpv_opengl_drm_params_v2,
    }

    impl Ctx {
        fn on(egl: Egl, display: egl::Display) -> Result<Ctx, String> {
            egl.initialize(display).map_err(|e| format!("initialize: {e}"))?;
            egl.bind_api(egl::OPENGL_API).map_err(|e| format!("bind_api: {e}"))?;
            let attrs = [egl::SURFACE_TYPE, egl::PBUFFER_BIT, egl::RENDERABLE_TYPE, egl::OPENGL_BIT, egl::RED_SIZE, 8, egl::GREEN_SIZE, 8, egl::BLUE_SIZE, 8, egl::NONE];
            let config = egl.choose_first_config(display, &attrs).map_err(|e| format!("config: {e}"))?.ok_or("no config")?;
            let context = egl.create_context(display, config, None, &[egl::NONE]).map_err(|e| format!("context: {e}"))?;
            // Surfaceless if the driver allows it (EGL_KHR_surfaceless_context), else a 1x1 pbuffer.
            let surface = if egl.make_current(display, None, None, Some(context)).is_ok() {
                None
            } else {
                let s = egl.create_pbuffer_surface(display, config, &[egl::WIDTH, 1, egl::HEIGHT, 1, egl::NONE]).map_err(|e| format!("pbuffer: {e}"))?;
                egl.make_current(display, Some(s), Some(s), Some(context)).map_err(|e| format!("make_current: {e}"))?;
                Some(s)
            };
            let node = render_node(&egl, display).and_then(|path| Some((path.clone(), std::fs::OpenOptions::new().read(true).write(true).open(path).ok()?)));
            let render_fd = node.as_ref().map_or(-1, |(_, f)| f.as_raw_fd());
            let drm = mpv_opengl_drm_params_v2 { fd: -1, crtc_id: -1, connector_id: -1, atomic_request_ptr: std::ptr::null_mut(), render_fd };
            Ok(Ctx { egl, display, context, surface, node, drm })
        }

        pub fn proc_address(&self, name: &CStr) -> *const c_void {
            self.egl.get_proc_address(name.to_str().unwrap_or("")).map_or(std::ptr::null(), |f| f as *const c_void)
        }

        /// mpv's VAAPI zero-copy (Intel/AMD) needs a VA display: without X11/Wayland handles it opens
        /// one on this render node ("DRM render node. Used for VAAPI interop", render_gl.h).
        pub fn display_param(&self) -> Option<mpv_render_param> {
            self.node.as_ref()?;
            Some(mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_DRM_DISPLAY_V2, data: &self.drm as *const _ as *mut c_void })
        }

        pub fn render_node(&self) -> Option<&str> {
            self.node.as_ref().map(|(p, _)| p.as_str())
        }
    }

    /// The DRM render node (/dev/dri/renderD128) of the GPU behind `display` (EGL_EXT_device_query).
    fn render_node(egl: &Egl, display: egl::Display) -> Option<String> {
        if !has_client_ext(egl, "EGL_EXT_device_query") && !has_client_ext(egl, "EGL_EXT_device_base") {
            return None;
        }
        let attrib: QueryDisplayAttrib = unsafe { std::mem::transmute(egl.get_proc_address("eglQueryDisplayAttribEXT")?) };
        let mut device: isize = 0;
        if unsafe { attrib(display.as_ptr(), DEVICE_EXT, &mut device) } != egl::TRUE || device == 0 {
            return None;
        }
        let device = device as *mut c_void;
        let exts = device_string(egl, device, egl::EXTENSIONS).unwrap_or_default();
        if exts.split(' ').any(|e| e == "EGL_EXT_device_drm_render_node")
            && let Some(node) = device_string(egl, device, DRM_RENDER_NODE_FILE_EXT)
        {
            return Some(node);
        }
        // Older drivers name only the primary node (/dev/dri/card1): its render node is in sysfs.
        let card = device_string(egl, device, DRM_DEVICE_FILE_EXT)?;
        std::fs::read_dir(format!("/sys/class/drm/{}/device/drm", card.rsplit('/').next()?))
            .ok()?
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .find(|n| n.starts_with("renderD"))
            .map(|n| format!("/dev/dri/{n}"))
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

    pub const ATTEMPTS: [(&str, fn() -> Result<Ctx, String>); 1] = [("WGL", Ctx::new)];

    pub struct Ctx {
        hwnd: HWND,
        hdc: HDC,
        hglrc: HGLRC,
        opengl32: HMODULE,
    }

    impl Ctx {
        fn new() -> Result<Ctx, String> {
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

        /// Windows decoders (d3d11va-copy, nvdec) need no display handle from us.
        pub fn display_param(&self) -> Option<libmpv2_sys::mpv_render_param> {
            None
        }

        pub fn render_node(&self) -> Option<&str> {
            None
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

#[cfg(test)]
mod tests {
    #[test]
    fn cpu_emulated_opengl_is_refused() {
        assert!(super::is_software("llvmpipe (LLVM 22.1.2, 256 bits)"));
        assert!(super::is_software("zink Vulkan 1.4(llvmpipe (LLVM 22.1.2, 256 bits) (MESA_LLVMPIPE))"));
        assert!(super::is_software("Software Rasterizer"));
        assert!(super::is_software("GDI Generic"));
        assert!(!super::is_software("NVIDIA GeForce GTX 970/PCIe/SSE2"));
        assert!(!super::is_software("Mesa Intel(R) UHD Graphics 620 (KBL GT2)"));
        assert!(!super::is_software("AMD Radeon Graphics (radeonsi, renoir, LLVM 19.1.7, DRM 3.61)"));
        assert!(!super::is_software("virgl (NVIDIA GeForce GTX 970/PCIe/SSE2)")); // VM with host GPU
    }
}
