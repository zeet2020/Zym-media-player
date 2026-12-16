//! OpenGL rendering (Linux, test): mpv's GPU renderer (scalers, dithering, HDR tone mapping)
//! draws into an offscreen framebuffer on a windowless EGL context, and the frame is read back
//! into the same BGRA buffer the software renderer fills. The rest of the pipeline is unchanged.

use std::ffi::{CStr, c_char, c_void};

use glow::HasContext;
use khronos_egl as egl;
use libmpv2_sys::*;

type Egl = egl::DynamicInstance<egl::EGL1_5>;

const PLATFORM_SURFACELESS_MESA: egl::Enum = 0x31DD;

pub struct Gl {
    egl: Box<Egl>, // boxed: mpv keeps a pointer to it for get_proc_address
    display: egl::Display,
    context: egl::Context,
    surface: Option<egl::Surface>,
    gl: glow::Context,
    fbo: glow::Framebuffer,
    tex: glow::Texture,
    size: (i32, i32),
}

unsafe extern "C" fn get_proc_address(ctx: *mut c_void, name: *const c_char) -> *mut c_void {
    let egl = unsafe { &*(ctx as *const Egl) };
    let name = unsafe { CStr::from_ptr(name) }.to_str().unwrap_or("");
    egl.get_proc_address(name).map_or(std::ptr::null_mut(), |f| f as *mut c_void)
}

impl Gl {
    /// Create the EGL context and make it current on the calling thread (the render thread).
    pub fn new() -> Result<Gl, String> {
        let egl = Box::new(unsafe { Egl::load_required_from_filename("libEGL.so.1") }.map_err(|e| format!("libEGL: {e}"))?);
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
        let gl = unsafe { glow::Context::from_loader_function(|n| egl.get_proc_address(n).map_or(std::ptr::null(), |f| f as *const c_void)) };
        let (fbo, tex) = unsafe { (gl.create_framebuffer()?, gl.create_texture()?) };
        Ok(Gl { egl, display, context, surface, gl, fbo, tex, size: (0, 0) })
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
                get_proc_address_ctx: &*self.egl as *const Egl as *mut c_void,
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
                // ponytail: synchronous read-back stalls until the GPU is done; PBOs if it costs frames.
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
        self.egl.make_current(self.display, None, None, None).ok();
        self.egl.destroy_context(self.display, self.context).ok();
        if let Some(s) = self.surface {
            self.egl.destroy_surface(self.display, s).ok();
        }
    }
}
