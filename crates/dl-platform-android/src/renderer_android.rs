//! Direct Android `libEGL.so` + `libGLESv2.so` presenter for `dl-compositor`.
//!
//! Avoids Smithay's `backend_egl` `LazyLock` which hardcodes Linux SONAME
//! `libEGL.so.1` and panics on Android (`/system/lib64/libEGL.so`).
//! Composites cached `dl-ui::Canvas` chrome spans and real Wayland `wl_shm`
//! window surface trees in exact z-order using a minimal GLES2 quad shader.

use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_int, c_uint, c_void};

use dl_core::{ColorRgba, DesignTokens, Rect, ThemeMode, WindowId};
use dl_shell::{GlassSurface, SceneCommand};
use smithay::backend::allocator::{Buffer as _, Format as DmabufFormat};
use smithay::backend::renderer::utils::RendererSurfaceStateUserData;
use smithay::output::Output;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_shm::Format as ShmFormat;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Resource;
use smithay::wayland::compositor::{
    with_states, with_surface_tree_downward, SubsurfaceCachedState, TraversalAction,
};
use smithay::wayland::dmabuf::get_dmabuf;
use smithay::wayland::shm::with_buffer_contents;
use smithay::wayland::viewporter::ViewportCachedState;

use dl_compositor::chrome::{rasterize_span_to_canvas, span_bounds_and_key};
use dl_compositor::DlCompositorState;
use dl_graphics::{
    is_software_renderer_name, BufferFlowStage, DriverWorkaround, ExtendedRenderMetrics,
    FramePacer, GpuBackendKind, GpuDiagnosticsReport, HORIZON_FRAG_GLES2 as FRAG_SRC,
    HORIZON_VERT_GLES2 as VERT_SRC,
};
use crate::dmabuf_android::{AndroidZeroCopyCaps, DmabufAndroidApi, RawAhbTex};

const RTLD_LAZY: c_int = 1;

const EGL_DEFAULT_DISPLAY: *mut c_void = core::ptr::null_mut();
const EGL_NO_DISPLAY: *mut c_void = core::ptr::null_mut();
const EGL_NO_CONTEXT: *mut c_void = core::ptr::null_mut();
const EGL_NO_SURFACE: *mut c_void = core::ptr::null_mut();
const EGL_RED_SIZE: c_int = 0x3024;
const EGL_GREEN_SIZE: c_int = 0x3023;
const EGL_BLUE_SIZE: c_int = 0x3022;
const EGL_ALPHA_SIZE: c_int = 0x3021;
const EGL_SURFACE_TYPE: c_int = 0x3033;
#[cfg(test)]
const EGL_PBUFFER_BIT: c_int = 0x0001;
const EGL_WINDOW_BIT: c_int = 0x0004;
const EGL_RENDERABLE_TYPE: c_int = 0x3040;
const EGL_OPENGL_ES2_BIT: c_int = 0x0004;
const EGL_HEIGHT: c_int = 0x3056;
const EGL_WIDTH: c_int = 0x3057;
const EGL_EXTENSIONS: c_int = 0x3055;
const EGL_CONTEXT_CLIENT_VERSION: c_int = 0x3098;
const EGL_CONTEXT_LOST: c_int = 0x300E;
const EGL_BUFFER_AGE_EXT: c_int = 0x313D;
const EGL_NONE: c_int = 0x3038;

const GL_NO_ERROR: c_uint = 0;
const GL_VENDOR: c_uint = 0x1F00;
const GL_RENDERER: c_uint = 0x1F01;
const GL_VERSION: c_uint = 0x1F02;
const GL_UNPACK_ROW_LENGTH: c_uint = 0x0CF2;

const GL_COLOR_BUFFER_BIT: c_uint = 0x0000_4000;
const GL_TRIANGLE_STRIP: c_uint = 0x0005;
const GL_BLEND: c_uint = 0x0BE2;
const GL_ONE: c_uint = 1;
const GL_ONE_MINUS_SRC_ALPHA: c_uint = 0x0303;
const GL_TEXTURE_2D: c_uint = 0x0DE1;
const GL_TEXTURE0: c_uint = 0x84C0;
const GL_TEXTURE1: c_uint = 0x84C1;
const GL_TEXTURE_MIN_FILTER: c_uint = 0x2801;
const GL_TEXTURE_MAG_FILTER: c_uint = 0x2800;
const GL_TEXTURE_WRAP_S: c_uint = 0x2802;
const GL_TEXTURE_WRAP_T: c_uint = 0x2803;
const GL_LINEAR: c_int = 0x2601;
const GL_CLAMP_TO_EDGE: c_int = 0x812F;
const GL_UNPACK_ALIGNMENT: c_uint = 0x0CF5;
const GL_RGBA: c_uint = 0x1908;
const GL_UNSIGNED_BYTE: c_uint = 0x1401;
const GL_FLOAT: c_uint = 0x1406;
const GL_VERTEX_SHADER: c_uint = 0x8B31;
const GL_FRAGMENT_SHADER: c_uint = 0x8B30;
const GL_COMPILE_STATUS: c_uint = 0x8B81;
const GL_LINK_STATUS: c_uint = 0x8B82;
const GL_FRAMEBUFFER: c_uint = 0x8D40;
const GL_COLOR_ATTACHMENT0: c_uint = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: c_uint = 0x8CD5;

extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

unsafe fn open_any(names: &[&[u8]]) -> Result<*mut c_void, String> {
    for name in names {
        let h = dlopen(name.as_ptr() as *const c_char, RTLD_LAZY);
        if !h.is_null() {
            return Ok(h);
        }
    }
    Err(format!(
        "dlopen failed for {:?}",
        names
            .iter()
            .map(|b| String::from_utf8_lossy(&b[..b.len().saturating_sub(1)]).into_owned())
            .collect::<Vec<_>>()
    ))
}

unsafe fn sym<T>(handle: *mut c_void, name: &[u8]) -> Result<T, String> {
    let p = dlsym(handle, name.as_ptr() as *const c_char);
    if p.is_null() {
        return Err(format!(
            "missing symbol {}",
            String::from_utf8_lossy(&name[..name.len().saturating_sub(1)])
        ));
    }
    Ok(core::mem::transmute_copy(&p))
}

struct EglApi {
    get_display: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    initialize: unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_uint,
    query_string: Option<unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char>,
    choose_config:
        unsafe extern "C" fn(*mut c_void, *const c_int, *mut *mut c_void, c_int, *mut c_int) -> c_uint,
    create_context:
        unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const c_int) -> *mut c_void,
    create_window_surface:
        unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const c_int) -> *mut c_void,
    #[cfg(test)]
    create_pbuffer_surface:
        unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_int) -> *mut c_void,
    make_current:
        unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> c_uint,
    query_surface: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int, *mut c_int) -> c_uint,
    swap_buffers: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint,
    swap_buffers_with_damage:
        Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_int, c_int) -> c_uint>,
    presentation_time: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, i64) -> c_uint>,
    destroy_surface: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint,
    destroy_context: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint,
    terminate: unsafe extern "C" fn(*mut c_void) -> c_uint,
    get_error: unsafe extern "C" fn() -> c_int,
}

impl EglApi {
    unsafe fn load() -> Result<Self, String> {
        let h = open_any(&[b"libEGL.so\0", b"libEGL.so.1\0"])?;
        let get_proc_address: Option<unsafe extern "C" fn(*const c_char) -> *mut c_void> =
            sym(h, b"eglGetProcAddress\0").ok();
        let query_string: Option<unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char> =
            sym(h, b"eglQueryString\0").ok();
        let load_opt = |name: &[u8]| -> Option<*mut c_void> {
            get_proc_address
                .and_then(|gp| {
                    let p = gp(name.as_ptr() as *const c_char);
                    (!p.is_null()).then_some(p)
                })
                .or_else(|| {
                    let p = dlsym(h, name.as_ptr() as *const c_char);
                    (!p.is_null()).then_some(p)
                })
        };
        let swap_buffers_with_damage = load_opt(b"eglSwapBuffersWithDamageKHR\0")
            .map(|p| core::mem::transmute_copy(&p));
        let presentation_time = load_opt(b"eglPresentationTimeANDROID\0")
            .map(|p| core::mem::transmute_copy(&p));
        Ok(Self {
            get_display: sym(h, b"eglGetDisplay\0")?,
            initialize: sym(h, b"eglInitialize\0")?,
            query_string,
            choose_config: sym(h, b"eglChooseConfig\0")?,
            create_context: sym(h, b"eglCreateContext\0")?,
            create_window_surface: sym(h, b"eglCreateWindowSurface\0")?,
            #[cfg(test)]
            create_pbuffer_surface: sym(h, b"eglCreatePbufferSurface\0")?,
            make_current: sym(h, b"eglMakeCurrent\0")?,
            query_surface: sym(h, b"eglQuerySurface\0")?,
            swap_buffers: sym(h, b"eglSwapBuffers\0")?,
            swap_buffers_with_damage,
            presentation_time,
            destroy_surface: sym(h, b"eglDestroySurface\0")?,
            destroy_context: sym(h, b"eglDestroyContext\0")?,
            terminate: sym(h, b"eglTerminate\0")?,
            get_error: sym(h, b"eglGetError\0")?,
        })
    }
}

struct GlesApi {
    create_shader: unsafe extern "C" fn(c_uint) -> c_uint,
    shader_source: unsafe extern "C" fn(c_uint, c_int, *const *const c_char, *const c_int),
    compile_shader: unsafe extern "C" fn(c_uint),
    get_shader_iv: unsafe extern "C" fn(c_uint, c_uint, *mut c_int),
    get_shader_info_log: unsafe extern "C" fn(c_uint, c_int, *mut c_int, *mut c_char),
    delete_shader: unsafe extern "C" fn(c_uint),
    create_program: unsafe extern "C" fn() -> c_uint,
    attach_shader: unsafe extern "C" fn(c_uint, c_uint),
    link_program: unsafe extern "C" fn(c_uint),
    get_program_iv: unsafe extern "C" fn(c_uint, c_uint, *mut c_int),
    get_program_info_log: unsafe extern "C" fn(c_uint, c_int, *mut c_int, *mut c_char),
    delete_program: unsafe extern "C" fn(c_uint),
    use_program: unsafe extern "C" fn(c_uint),
    get_attrib_location: unsafe extern "C" fn(c_uint, *const c_char) -> c_int,
    get_uniform_location: unsafe extern "C" fn(c_uint, *const c_char) -> c_int,
    uniform_1f: unsafe extern "C" fn(c_int, f32),
    uniform_2f: unsafe extern "C" fn(c_int, f32, f32),
    uniform_4f: unsafe extern "C" fn(c_int, f32, f32, f32, f32),
    uniform_1i: unsafe extern "C" fn(c_int, c_int),
    gen_framebuffers: unsafe extern "C" fn(c_int, *mut c_uint),
    delete_framebuffers: unsafe extern "C" fn(c_int, *const c_uint),
    bind_framebuffer: unsafe extern "C" fn(c_uint, c_uint),
    framebuffer_texture_2d: unsafe extern "C" fn(c_uint, c_uint, c_uint, c_uint, c_int),
    check_framebuffer_status: unsafe extern "C" fn(c_uint) -> c_uint,
    enable_vertex_attrib_array: unsafe extern "C" fn(c_uint),
    vertex_attrib_pointer:
        unsafe extern "C" fn(c_uint, c_int, c_uint, u8, c_int, *const c_void),
    draw_arrays: unsafe extern "C" fn(c_uint, c_int, c_int),
    viewport: unsafe extern "C" fn(c_int, c_int, c_int, c_int),
    clear_color: unsafe extern "C" fn(f32, f32, f32, f32),
    clear: unsafe extern "C" fn(c_uint),
    enable: unsafe extern "C" fn(c_uint),
    disable: unsafe extern "C" fn(c_uint),
    blend_func: unsafe extern "C" fn(c_uint, c_uint),
    gen_textures: unsafe extern "C" fn(c_int, *mut c_uint),
    delete_textures: unsafe extern "C" fn(c_int, *const c_uint),
    active_texture: unsafe extern "C" fn(c_uint),
    bind_texture: unsafe extern "C" fn(c_uint, c_uint),
    tex_parameter_i: unsafe extern "C" fn(c_uint, c_uint, c_int),
    pixel_store_i: unsafe extern "C" fn(c_uint, c_int),
    tex_image_2d: unsafe extern "C" fn(
        c_uint,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_uint,
        c_uint,
        *const c_void,
    ),
    tex_sub_image_2d: Option<
        unsafe extern "C" fn(
            c_uint,
            c_int,
            c_int,
            c_int,
            c_int,
            c_int,
            c_uint,
            c_uint,
            *const c_void,
        ),
    >,
    get_string: Option<unsafe extern "C" fn(c_uint) -> *const c_char>,
    get_error: Option<unsafe extern "C" fn() -> c_uint>,
    #[cfg(test)]
    read_pixels:
        unsafe extern "C" fn(c_int, c_int, c_int, c_int, c_uint, c_uint, *mut c_void),
}

impl GlesApi {
    unsafe fn load() -> Result<Self, String> {
        let h = open_any(&[b"libGLESv2.so\0", b"libGLESv2.so.2\0"])?;
        Ok(Self {
            create_shader: sym(h, b"glCreateShader\0")?,
            shader_source: sym(h, b"glShaderSource\0")?,
            compile_shader: sym(h, b"glCompileShader\0")?,
            get_shader_iv: sym(h, b"glGetShaderiv\0")?,
            get_shader_info_log: sym(h, b"glGetShaderInfoLog\0")?,
            delete_shader: sym(h, b"glDeleteShader\0")?,
            create_program: sym(h, b"glCreateProgram\0")?,
            attach_shader: sym(h, b"glAttachShader\0")?,
            link_program: sym(h, b"glLinkProgram\0")?,
            get_program_iv: sym(h, b"glGetProgramiv\0")?,
            get_program_info_log: sym(h, b"glGetProgramInfoLog\0")?,
            delete_program: sym(h, b"glDeleteProgram\0")?,
            use_program: sym(h, b"glUseProgram\0")?,
            get_attrib_location: sym(h, b"glGetAttribLocation\0")?,
            get_uniform_location: sym(h, b"glGetUniformLocation\0")?,
            uniform_1f: sym(h, b"glUniform1f\0")?,
            uniform_2f: sym(h, b"glUniform2f\0")?,
            uniform_4f: sym(h, b"glUniform4f\0")?,
            uniform_1i: sym(h, b"glUniform1i\0")?,
            gen_framebuffers: sym(h, b"glGenFramebuffers\0")?,
            delete_framebuffers: sym(h, b"glDeleteFramebuffers\0")?,
            bind_framebuffer: sym(h, b"glBindFramebuffer\0")?,
            framebuffer_texture_2d: sym(h, b"glFramebufferTexture2D\0")?,
            check_framebuffer_status: sym(h, b"glCheckFramebufferStatus\0")?,
            enable_vertex_attrib_array: sym(h, b"glEnableVertexAttribArray\0")?,
            vertex_attrib_pointer: sym(h, b"glVertexAttribPointer\0")?,
            draw_arrays: sym(h, b"glDrawArrays\0")?,
            viewport: sym(h, b"glViewport\0")?,
            clear_color: sym(h, b"glClearColor\0")?,
            clear: sym(h, b"glClear\0")?,
            enable: sym(h, b"glEnable\0")?,
            disable: sym(h, b"glDisable\0")?,
            blend_func: sym(h, b"glBlendFunc\0")?,
            gen_textures: sym(h, b"glGenTextures\0")?,
            delete_textures: sym(h, b"glDeleteTextures\0")?,
            active_texture: sym(h, b"glActiveTexture\0")?,
            bind_texture: sym(h, b"glBindTexture\0")?,
            tex_parameter_i: sym(h, b"glTexParameteri\0")?,
            pixel_store_i: sym(h, b"glPixelStorei\0")?,
            tex_image_2d: sym(h, b"glTexImage2D\0")?,
            tex_sub_image_2d: sym(h, b"glTexSubImage2D\0").ok(),
            get_string: sym(h, b"glGetString\0").ok(),
            get_error: sym(h, b"glGetError\0").ok(),
            #[cfg(test)]
            read_pixels: sym(h, b"glReadPixels\0")?,
        })
    }
}

struct GlProgram {
    id: c_uint,
    a_pos: c_int,
    u_rect: c_int,
    u_viewport: c_int,
    u_uv_rect: c_int,
    u_tex: c_int,
    u_sharp_tex: c_int,
    u_swizzle: c_int,
    u_rect_size: c_int,
    u_radius: c_int,
    u_blur_dir: c_int,
    u_tint: c_int,
    u_adaptive_tint: c_int,
    u_sharp_uv: c_int,
    u_blur_mix: c_int,
    u_top_hl: c_int,
}

/// Samples dominant hue from an RGBA wallpaper buffer, clamping saturation <= 35%
/// and returning `(r, g, b, adaptive_alpha <= 0.12)` per the shell design spec.
fn sample_adaptive_tint(rgba: &[u8]) -> (f32, f32, f32, f32) {
    let px_count = rgba.len() / 4;
    if px_count == 0 {
        return (0.40, 0.52, 0.78, 0.08);
    }
    let step = (px_count / 512).max(1);
    let (mut sr, mut sg, mut sb, mut n) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    let mut i = 0usize;
    while i < px_count {
        let off = i * 4;
        sr += rgba[off] as f32 / 255.0;
        sg += rgba[off + 1] as f32 / 255.0;
        sb += rgba[off + 2] as f32 / 255.0;
        n += 1.0;
        i += step;
    }
    let (mut r, mut g, mut b) = (sr / n, sg / n, sb / n);
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    let sat = if max_c > 0.001 { (max_c - min_c) / max_c } else { 0.0 };
    if sat > 0.35 {
        let k = 0.35 / sat;
        r = luma + (r - luma) * k;
        g = luma + (g - luma) * k;
        b = luma + (b - luma) * k;
    }
    (r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0), (sat * 0.10).min(0.035))
}

fn glass_surface_tint(surface: GlassSurface, dark: bool, opacity_pct: u8) -> (f32, f32, f32, f32) {
    let t = (opacity_pct.clamp(10, 100) as f32) / 100.0;
    let (r, g, b, lo, hi) = match (surface, dark) {
        (GlassSurface::TopBar, true) => (12.0 / 255.0, 14.0 / 255.0, 22.0 / 255.0, 0.04, 0.44),
        (GlassSurface::TopBar, false) => (252.0 / 255.0, 253.0 / 255.0, 255.0 / 255.0, 0.06, 0.52),
        (GlassSurface::Dock, true) => (14.0 / 255.0, 18.0 / 255.0, 30.0 / 255.0, 0.08, 0.46),
        (GlassSurface::Dock, false) => (250.0 / 255.0, 252.0 / 255.0, 255.0 / 255.0, 0.10, 0.48),
        (GlassSurface::ClockPill, true) => (12.0 / 255.0, 14.0 / 255.0, 24.0 / 255.0, 0.24, 0.58),
        (GlassSurface::ClockPill, false) => (12.0 / 255.0, 14.0 / 255.0, 24.0 / 255.0, 0.26, 0.58),
        (GlassSurface::Panel, true) => (16.0 / 255.0, 18.0 / 255.0, 26.0 / 255.0, 0.18, 0.78),
        (GlassSurface::Panel, false) => (250.0 / 255.0, 251.0 / 255.0, 255.0 / 255.0, 0.22, 0.82),
        (GlassSurface::Window, true) => (16.0 / 255.0, 18.0 / 255.0, 26.0 / 255.0, 0.18, 0.82),
        (GlassSurface::Window, false) => (248.0 / 255.0, 250.0 / 255.0, 254.0 / 255.0, 0.22, 0.86),
    };
    (r, g, b, (lo + (hi - lo) * t).clamp(0.03, 0.90))
}

enum CachedLayer {
    Wallpaper {
        rect: Rect,
        tex_id: c_uint,
        uv_rect: (f32, f32, f32, f32),
    },
    GlassBackdrop {
        rect: Rect,
        radius: f32,
        surface: GlassSurface,
    },
    GpuGradientRect {
        rect: Rect,
        top: ColorRgba,
        bottom: ColorRgba,
        border: Option<ColorRgba>,
        top_highlight: Option<ColorRgba>,
        radius: f32,
        shadow_spread: f32,
        shadow_offset_y: f32,
        shadow_alpha: u8,
    },
    Chrome {
        logical_pos: (i32, i32),
        logical_size: (i32, i32),
        tex_id: c_uint,
    },
    WindowSlot {
        window_id: WindowId,
        dest: Rect,
        in_overview: bool,
    },
}

struct WallpaperCache {
    logical_w: u32,
    logical_h: u32,
    dark: bool,
    variant: u8,
    revision: u64,
    tex_id: c_uint,
    uv_rect: (f32, f32, f32, f32),
    blur_tex_id: Option<c_uint>,
    adaptive_tint: (f32, f32, f32, f32),
}

struct ChromeTex {
    tex_id: c_uint,
    logical_size: (i32, i32),
    last_used_gen: u64,
}

struct WindowTex {
    tex_id: c_uint,
    egl_image: *mut c_void,
    revision: u64,
    width: f32,
    height: f32,
    tex_size: (i32, i32),
    swizzle: c_int,
    y_inverted: bool,
    buffer_id: Option<ObjectId>,
}

struct DrawnSurface {
    tex_id: c_uint,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    swizzle: c_int,
    y_inverted: bool,
    is_root: bool,
    uploaded: bool,
}

/// Maps a logical vertical UV range `[0.0, v_clip]` to `(v0, v1)` for `HORIZON_VERT_GLES2`
/// (`v_uv = u_uv_rect.xy + a_pos * u_uv_rect.zw`).
/// For Y-inverted DMA-BUF buffers (`DmabufFlags::Y_INVERT`), `v = 1.0` is the visual top edge,
/// so `[0.0, v_clip]` maps to `(1.0, 1.0 - v_clip)` (`(1.0, 0.0)` when unclipped).
fn resolve_v_range(v_clip: f32, y_inverted: bool) -> (f32, f32) {
    let v = v_clip.clamp(0.0, 1.0);
    if y_inverted {
        (1.0, 1.0 - v)
    } else {
        (0.0, v)
    }
}

/// Unions two top-left physical `[x, y, w, h]` damage rects, ignoring empty rects.
fn union_damage_rect(acc: Option<[i32; 4]>, next: [i32; 4]) -> Option<[i32; 4]> {
    if next[2] <= 0 || next[3] <= 0 {
        return acc;
    }
    let Some(a) = acc else {
        return Some(next);
    };
    if a[2] <= 0 || a[3] <= 0 {
        return Some(next);
    }
    let x0 = a[0].min(next[0]);
    let y0 = a[1].min(next[1]);
    let x1 = a[0].saturating_add(a[2]).max(next[0].saturating_add(next[2]));
    let y1 = a[1].saturating_add(a[3]).max(next[1].saturating_add(next[3]));
    Some([x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0)])
}

/// Converts a top-left logical `Rect` to a clipped top-left physical `[x, y, w, h]` damage rect.
fn logical_rect_to_px_damage(
    rect: Rect,
    px_scale_x: f32,
    px_scale_y: f32,
    vw: i32,
    vh: i32,
    pad_px: i32,
) -> Option<[i32; 4]> {
    if rect.width == 0 || rect.height == 0 || vw <= 0 || vh <= 0 {
        return None;
    }
    let x0 = ((rect.x as f32 * px_scale_x).floor() as i32 - pad_px).clamp(0, vw);
    let y0 = ((rect.y as f32 * px_scale_y).floor() as i32 - pad_px).clamp(0, vh);
    let x1 = (((rect.x as f64 + rect.width as f64) * px_scale_x as f64).ceil() as i32 + pad_px)
        .clamp(0, vw);
    let y1 = (((rect.y as f64 + rect.height as f64) * px_scale_y as f64).ceil() as i32 + pad_px)
        .clamp(0, vh);
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some([x0, y0, x1 - x0, y1 - y0])
    }
}

/// Converts a top-left physical `[x, y, w, h]` damage rect into bottom-left EGL coordinates
/// for `eglSwapBuffersWithDamageKHR`, clamped to `[0, 0, vw, vh]`.
fn damage_to_egl_rect(dmg: [i32; 4], vw: i32, vh: i32) -> [i32; 4] {
    if vw <= 0 || vh <= 0 || dmg[2] <= 0 || dmg[3] <= 0 {
        return [0, 0, vw.max(0), vh.max(0)];
    }
    let x0 = dmg[0].clamp(0, vw);
    let y0_top = dmg[1].clamp(0, vh);
    let x1 = dmg[0].saturating_add(dmg[2]).clamp(0, vw);
    let y1_top = dmg[1].saturating_add(dmg[3]).clamp(0, vh);
    let w = x1 - x0;
    let h = y1_top - y0_top;
    if w <= 0 || h <= 0 {
        return [0, 0, vw, vh];
    }
    let egl_y = vh - y1_top;
    [x0, egl_y, w, h]
}

pub struct AndroidEglPresenter {
    egl: EglApi,
    gl: GlesApi,
    dmabuf_api: Option<DmabufAndroidApi>,
    display: *mut c_void,
    config: *mut c_void,
    context: *mut c_void,
    surface: *mut c_void,
    program: Option<GlProgram>,
    clear_color: (f32, f32, f32, f32),
    last_scene: Vec<SceneCommand>,
    last_buf_scale: i32,
    last_glass_opacity: u8,
    last_blur_enabled: bool,
    last_surface_revision: u64,
    last_wallpaper_revision: u64,
    last_kit_gen: u64,
    last_surf_size: (c_int, c_int),
    force_redraw: bool,
    pending_damage: Option<[i32; 4]>,
    wallpaper_cache: Option<WallpaperCache>,
    cached_layers: Vec<CachedLayer>,
    chrome_cache: HashMap<u64, ChromeTex>,
    cache_gen: u64,
    window_textures: HashMap<ObjectId, WindowTex>,
    ahb_textures: HashMap<WindowId, RawAhbTex>,
    /// Persistent GL textures for `[top_bar, dock, overlay]` storing
    /// `(tex_id, rect, generation)` driven by O(1) structural chrome
    /// generation tracking (zero full-buffer pixel hashing, exact geometry).
    kit_layer_textures: [Option<(c_uint, Rect, u64)>; 3],
    tight_scratch: Vec<u8>,
    gl_vendor: String,
    gl_renderer: String,
    gl_version: String,
    is_software: bool,
    is_gles3: bool,
    is_window_surface: bool,
    has_swap_with_damage: bool,
    has_buffer_age: bool,
    has_presentation_time: bool,
    dmabuf_format_count: usize,
    pending_presentation_ns: Option<i64>,
    metrics: ExtendedRenderMetrics,
    frame_pacer: FramePacer,
}

fn to_clear_rgba(c: ColorRgba) -> (f32, f32, f32, f32) {
    let a = c.a as f32 / 255.0;
    (
        (c.r as f32 / 255.0) * a,
        (c.g as f32 / 255.0) * a,
        (c.b as f32 / 255.0) * a,
        a,
    )
}

unsafe fn compile_shader(gl: &GlesApi, kind: c_uint, src: &[u8]) -> Result<c_uint, String> {
    let shader = (gl.create_shader)(kind);
    if shader == 0 {
        return Err(String::from("glCreateShader returned 0"));
    }
    let ptr = src.as_ptr() as *const c_char;
    (gl.shader_source)(shader, 1, &ptr, core::ptr::null());
    (gl.compile_shader)(shader);
    let mut ok: c_int = 0;
    (gl.get_shader_iv)(shader, GL_COMPILE_STATUS, &mut ok);
    if ok == 0 {
        let mut buf = [0u8; 512];
        let mut len: c_int = 0;
        (gl.get_shader_info_log)(shader, buf.len() as c_int, &mut len, buf.as_mut_ptr() as *mut c_char);
        (gl.delete_shader)(shader);
        let msg = String::from_utf8_lossy(&buf[..len.max(0) as usize]);
        return Err(format!("shader compile failed: {msg}"));
    }
    Ok(shader)
}

unsafe fn build_program(gl: &GlesApi) -> Result<GlProgram, String> {
    let vs = compile_shader(gl, GL_VERTEX_SHADER, VERT_SRC)?;
    let fs = match compile_shader(gl, GL_FRAGMENT_SHADER, FRAG_SRC) {
        Ok(s) => s,
        Err(e) => {
            (gl.delete_shader)(vs);
            return Err(e);
        }
    };
    let prog = (gl.create_program)();
    if prog == 0 {
        (gl.delete_shader)(vs);
        (gl.delete_shader)(fs);
        return Err(String::from("glCreateProgram returned 0"));
    }
    (gl.attach_shader)(prog, vs);
    (gl.attach_shader)(prog, fs);
    (gl.link_program)(prog);
    (gl.delete_shader)(vs);
    (gl.delete_shader)(fs);

    let mut ok: c_int = 0;
    (gl.get_program_iv)(prog, GL_LINK_STATUS, &mut ok);
    if ok == 0 {
        let mut buf = [0u8; 512];
        let mut len: c_int = 0;
        (gl.get_program_info_log)(prog, buf.len() as c_int, &mut len, buf.as_mut_ptr() as *mut c_char);
        (gl.delete_program)(prog);
        let msg = String::from_utf8_lossy(&buf[..len.max(0) as usize]);
        return Err(format!("program link failed: {msg}"));
    }
    Ok(GlProgram {
        id: prog,
        a_pos: (gl.get_attrib_location)(prog, b"a_pos\0".as_ptr() as *const c_char),
        u_rect: (gl.get_uniform_location)(prog, b"u_rect\0".as_ptr() as *const c_char),
        u_viewport: (gl.get_uniform_location)(prog, b"u_viewport\0".as_ptr() as *const c_char),
        u_uv_rect: (gl.get_uniform_location)(prog, b"u_uv_rect\0".as_ptr() as *const c_char),
        u_tex: (gl.get_uniform_location)(prog, b"u_tex\0".as_ptr() as *const c_char),
        u_sharp_tex: (gl.get_uniform_location)(prog, b"u_sharp_tex\0".as_ptr() as *const c_char),
        u_swizzle: (gl.get_uniform_location)(prog, b"u_swizzle\0".as_ptr() as *const c_char),
        u_rect_size: (gl.get_uniform_location)(prog, b"u_rect_size\0".as_ptr() as *const c_char),
        u_radius: (gl.get_uniform_location)(prog, b"u_radius\0".as_ptr() as *const c_char),
        u_blur_dir: (gl.get_uniform_location)(prog, b"u_blur_dir\0".as_ptr() as *const c_char),
        u_tint: (gl.get_uniform_location)(prog, b"u_tint\0".as_ptr() as *const c_char),
        u_adaptive_tint: (gl.get_uniform_location)(prog, b"u_adaptive_tint\0".as_ptr() as *const c_char),
        u_sharp_uv: (gl.get_uniform_location)(prog, b"u_sharp_uv\0".as_ptr() as *const c_char),
        u_blur_mix: (gl.get_uniform_location)(prog, b"u_blur_mix\0".as_ptr() as *const c_char),
        u_top_hl: (gl.get_uniform_location)(prog, b"u_top_hl\0".as_ptr() as *const c_char),
    })
}

unsafe fn create_egl_context(
    egl: &EglApi,
    display: *mut c_void,
    config: *mut c_void,
) -> Result<*mut c_void, String> {
    let ctx_attrs_gles3 = [EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE];
    let ctx_attrs_gles2 = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
    let mut ctx = (egl.create_context)(display, config, EGL_NO_CONTEXT, ctx_attrs_gles3.as_ptr());
    if ctx == EGL_NO_CONTEXT {
        ctx = (egl.create_context)(display, config, EGL_NO_CONTEXT, ctx_attrs_gles2.as_ptr());
    }
    if ctx == EGL_NO_CONTEXT {
        let err = (egl.get_error)();
        return Err(format!("eglCreateContext failed (err=0x{err:x})"));
    }
    Ok(ctx)
}

unsafe fn create_configured_texture(gl: &GlesApi) -> c_uint {
    let mut tex: c_uint = 0;
    (gl.gen_textures)(1, &mut tex);
    (gl.bind_texture)(GL_TEXTURE_2D, tex);
    (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    tex
}

impl AndroidEglPresenter {
    pub fn new(_output: &Output, mode: ThemeMode) -> Result<Self, String> {
        Self::new_with_surface_type(EGL_WINDOW_BIT, mode)
    }

    fn new_with_surface_type(surface_type: c_int, mode: ThemeMode) -> Result<Self, String> {
        // SAFETY: loads public Android NDK libEGL.so and libGLESv2.so without SONAME panic.
        unsafe {
            let egl = EglApi::load()?;
            let gl = GlesApi::load()?;

            let dpy = (egl.get_display)(EGL_DEFAULT_DISPLAY);
            if dpy == EGL_NO_DISPLAY {
                return Err(String::from("eglGetDisplay(DEFAULT_DISPLAY) returned NO_DISPLAY"));
            }
            let mut major: c_int = 0;
            let mut minor: c_int = 0;
            if (egl.initialize)(dpy, &mut major, &mut minor) == 0 {
                let err = (egl.get_error)();
                return Err(format!("eglInitialize failed (err=0x{err:x})"));
            }

            let attribs = [
                EGL_SURFACE_TYPE,
                surface_type,
                EGL_RENDERABLE_TYPE,
                EGL_OPENGL_ES2_BIT,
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
            let mut config: *mut c_void = core::ptr::null_mut();
            let mut num_configs: c_int = 0;
            if (egl.choose_config)(dpy, attribs.as_ptr(), &mut config, 1, &mut num_configs) == 0
                || num_configs < 1
                || config.is_null()
            {
                let _ = (egl.terminate)(dpy);
                return Err(String::from("eglChooseConfig found no RGBA8 GLES2 config"));
            }

            let ctx = match create_egl_context(&egl, dpy, config) {
                Ok(c) => c,
                Err(e) => {
                    let _ = (egl.terminate)(dpy);
                    return Err(e);
                }
            };

            let bg = DesignTokens::for_mode(mode).background;
            Ok(Self {
                egl,
                gl,
                dmabuf_api: None,
                display: dpy,
                config,
                context: ctx,
                surface: EGL_NO_SURFACE,
                program: None,
                clear_color: to_clear_rgba(bg),
                last_scene: Vec::new(),
                last_buf_scale: 0,
                last_glass_opacity: 30,
                last_blur_enabled: true,
                last_surface_revision: u64::MAX,
                last_wallpaper_revision: u64::MAX,
                last_kit_gen: u64::MAX,
                last_surf_size: (0, 0),
                force_redraw: true,
                pending_damage: None,
                wallpaper_cache: None,
                cached_layers: Vec::new(),
                chrome_cache: HashMap::new(),
                cache_gen: 0,
                window_textures: HashMap::new(),
                ahb_textures: HashMap::new(),
                kit_layer_textures: [None, None, None],
                tight_scratch: Vec::new(),
                gl_vendor: String::new(),
                gl_renderer: String::new(),
                gl_version: String::new(),
                is_software: false,
                is_gles3: false,
                is_window_surface: false,
                has_swap_with_damage: false,
                has_buffer_age: false,
                has_presentation_time: false,
                dmabuf_format_count: 0,
                pending_presentation_ns: None,
                metrics: ExtendedRenderMetrics::default(),
                frame_pacer: FramePacer::default(),
            })
        }
    }

    pub fn set_theme_mode(&mut self, mode: ThemeMode) {
        self.clear_color = to_clear_rgba(DesignTokens::for_mode(mode).background);
        self.last_scene.clear();
        self.force_redraw = true;
    }

    /// Attaches an Android `ANativeWindow*`.
    ///
    /// # Safety
    ///
    /// `native_window` must be non-null and remain valid until `detach_surface()`
    /// completes or this presenter is dropped.
    pub unsafe fn attach_native_window(
        &mut self,
        _output: &Output,
        native_window: *mut core::ffi::c_void,
    ) -> Result<(), String> {
        if native_window.is_null() {
            return Err(String::from("null native window"));
        }
        self.detach_surface();
        let surf = (self.egl.create_window_surface)(
            self.display,
            self.config,
            native_window,
            core::ptr::null(),
        );
        if surf == EGL_NO_SURFACE {
            let err = (self.egl.get_error)();
            return Err(format!("eglCreateWindowSurface failed (err=0x{err:x})"));
        }
        self.bind_surface(surf, true)
    }

    #[cfg(test)]
    fn attach_pbuffer(&mut self, width: i32, height: i32) -> Result<(), String> {
        self.detach_surface();
        let attribs = [EGL_WIDTH, width, EGL_HEIGHT, height, EGL_NONE];
        let surf = unsafe { (self.egl.create_pbuffer_surface)(self.display, self.config, attribs.as_ptr()) };
        if surf == EGL_NO_SURFACE {
            let err = unsafe { (self.egl.get_error)() };
            return Err(format!("eglCreatePbufferSurface failed (err=0x{err:x})"));
        }
        unsafe { self.bind_surface(surf, false) }
    }

    unsafe fn bind_surface(&mut self, surf: *mut c_void, is_window_surface: bool) -> Result<(), String> {
        if self.context == EGL_NO_CONTEXT {
            match create_egl_context(&self.egl, self.display, self.config) {
                Ok(ctx) => self.context = ctx,
                Err(e) => {
                    let _ = (self.egl.destroy_surface)(self.display, surf);
                    return Err(e);
                }
            }
        }
        if (self.egl.make_current)(self.display, surf, surf, self.context) == 0 {
            let err = (self.egl.get_error)();
            let _ = (self.egl.destroy_surface)(self.display, surf);
            if err == EGL_CONTEXT_LOST {
                self.metrics.context_losses = self.metrics.context_losses.saturating_add(1);
                self.reset_lost_context();
                eprintln!(
                    "dl-platform-android: EGL_CONTEXT_LOST (0x300e) #{} during eglMakeCurrent — reset lost context",
                    self.metrics.context_losses
                );
            }
            return Err(format!("eglMakeCurrent failed (err=0x{err:x})"));
        }
        self.surface = surf;
        self.is_window_surface = is_window_surface;
        if self.program.is_none() {
            self.program = Some(build_program(&self.gl)?);
        }
        if self.dmabuf_api.is_none() {
            self.dmabuf_api = Some(DmabufAndroidApi::probe(self.display));
        }
        let egl_exts = self
            .egl
            .query_string
            .and_then(|qs| {
                let p = qs(self.display, EGL_EXTENSIONS);
                (!p.is_null()).then(|| core::ffi::CStr::from_ptr(p).to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        self.has_swap_with_damage = self.egl.swap_buffers_with_damage.is_some()
            && egl_exts.split_whitespace().any(|e| e == "EGL_KHR_swap_buffers_with_damage");
        self.has_buffer_age = egl_exts.split_whitespace().any(|e| e == "EGL_EXT_buffer_age");
        self.has_presentation_time = self.egl.presentation_time.is_some()
            && egl_exts.split_whitespace().any(|e| e == "EGL_ANDROID_presentation_time");
        if let Some(gs) = self.gl.get_string {
            let q = |k: c_uint| -> String {
                let p = gs(k);
                if p.is_null() {
                    String::new()
                } else {
                    core::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            };
            self.gl_vendor = q(GL_VENDOR);
            self.gl_renderer = q(GL_RENDERER);
            self.gl_version = q(GL_VERSION);
            self.is_software = is_software_renderer_name(&self.gl_renderer);
            self.is_gles3 = self.gl_version.contains("OpenGL ES 3.");
        }
        self.dmabuf_format_count = self
            .dmabuf_api
            .as_ref()
            .map(|a| a.query_dmabuf_formats(self.display).len())
            .unwrap_or(0);
        self.last_scene.clear();
        self.force_redraw = true;
        Ok(())
    }

    pub fn zero_copy_caps(&self) -> AndroidZeroCopyCaps {
        self.dmabuf_api.as_ref().map(|a| a.caps).unwrap_or_default()
    }

    pub fn query_dmabuf_formats(&self) -> Vec<DmabufFormat> {
        match self.dmabuf_api.as_ref() {
            Some(api) => unsafe { api.query_dmabuf_formats(self.display) },
            None => Vec::new(),
        }
    }

    pub fn export_release_fence(&self) -> Option<std::os::unix::io::OwnedFd> {
        unsafe { self.dmabuf_api.as_ref()?.export_release_fence(self.display) }
    }

    /// Receives an `AHardwareBuffer` handle (+ optional acquire fence FD) from `sock_fd`
    /// and binds it zero-copy to `window_id` for direct GPU compositing.
    pub fn import_ahb_frame_from_socket(
        &mut self,
        window_id: WindowId,
        sock_fd: std::os::unix::io::RawFd,
        has_acquire_fence: bool,
    ) -> Result<bool, String> {
        self.import_ahb_frame_from_socket_checked(window_id, sock_fd, has_acquire_fence, None)
    }

    /// Variant of [`Self::import_ahb_frame_from_socket`] that validates the buffer dimensions
    /// against `expected_size` before creating an `EGLImageKHR` or waiting on the acquire fence.
    pub fn import_ahb_frame_from_socket_checked(
        &mut self,
        window_id: WindowId,
        sock_fd: std::os::unix::io::RawFd,
        has_acquire_fence: bool,
        expected_size: Option<(u32, u32)>,
    ) -> Result<bool, String> {
        if self.surface == EGL_NO_SURFACE {
            return Err("no active EGL surface".into());
        }
        if let Some((ew, eh)) = expected_size {
            if ew == 0 || eh == 0 {
                return Err(format!("invalid AHB dimensions {ew}x{eh}"));
            }
        }
        let Some(ref api) = self.dmabuf_api else {
            return Err("dmabuf/AHB API not probed".into());
        };
        let (tex, acquire_waited) = unsafe {
            let (tex, waited) = api.import_ahb_raw_checked(
                self.display,
                sock_fd,
                has_acquire_fence,
                expected_size,
                self.gl.gen_textures,
                self.gl.bind_texture,
            )?;
            (self.gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            (self.gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            (self.gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (self.gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            (tex, waited)
        };
        if let Some(old) = self.ahb_textures.insert(window_id, tex) {
            unsafe {
                api.destroy_ahb_raw(self.display, old, self.gl.delete_textures);
            }
        }
        self.metrics.zero_copy_imports = self.metrics.zero_copy_imports.saturating_add(1);
        self.metrics
            .flow
            .record(BufferFlowStage::AppToCompositor, true, 0);
        self.force_redraw = true;
        Ok(acquire_waited)
    }

    /// Releases cached zero-copy `EGLImageKHR` + textures for Wayland buffers destroyed by clients.
    pub fn destroy_buffers(&mut self, destroyed_ids: Vec<ObjectId>) {
        if destroyed_ids.is_empty() {
            return;
        }
        let dpy = self.display;
        let gl = &self.gl;
        let api = self.dmabuf_api.as_ref();
        self.window_textures.retain(|_, wt| {
            let dead = wt.buffer_id.as_ref().is_some_and(|bid| destroyed_ids.contains(bid));
            if dead {
                unsafe {
                    if !wt.egl_image.is_null() {
                        if let Some(a) = api {
                            a.destroy_image(dpy, wt.egl_image);
                        }
                    }
                    (gl.delete_textures)(1, &wt.tex_id);
                }
            }
            !dead
        });
    }

    pub fn detach_surface(&mut self) {
        if self.surface != EGL_NO_SURFACE {
            unsafe {
                self.clear_chrome_textures();
                for slot in &mut self.kit_layer_textures {
                    if let Some((tex_id, _, _)) = slot.take() {
                        (self.gl.delete_textures)(1, &tex_id);
                    }
                }
                if let Some(wc) = self.wallpaper_cache.take() {
                    (self.gl.delete_textures)(1, &wc.tex_id);
                    if let Some(bt) = wc.blur_tex_id {
                        (self.gl.delete_textures)(1, &bt);
                    }
                }
                for (_, wt) in self.window_textures.drain() {
                    if !wt.egl_image.is_null() {
                        if let Some(ref api) = self.dmabuf_api {
                            api.destroy_image(self.display, wt.egl_image);
                        }
                    }
                    (self.gl.delete_textures)(1, &wt.tex_id);
                }
                if let Some(ref api) = self.dmabuf_api {
                    for (_, ahb) in self.ahb_textures.drain() {
                        api.destroy_ahb_raw(self.display, ahb, self.gl.delete_textures);
                    }
                } else {
                    self.ahb_textures.clear();
                }
                if let Some(prog) = self.program.take() {
                    (self.gl.delete_program)(prog.id);
                }
                let _ = (self.egl.make_current)(
                    self.display,
                    EGL_NO_SURFACE,
                    EGL_NO_SURFACE,
                    EGL_NO_CONTEXT,
                );
                let _ = (self.egl.destroy_surface)(self.display, self.surface);
            }
            self.surface = EGL_NO_SURFACE;
            self.is_window_surface = false;
            self.pending_damage = None;
            self.last_scene.clear();
        }
    }

    fn reset_lost_context(&mut self) {
        self.detach_surface();
        unsafe {
            if self.context != EGL_NO_CONTEXT {
                let _ = (self.egl.destroy_context)(self.display, self.context);
                self.context = EGL_NO_CONTEXT;
            }
        }
        self.dmabuf_api = None;
        self.last_buf_scale = 0;
        self.last_surface_revision = u64::MAX;
        self.last_wallpaper_revision = u64::MAX;
        self.last_kit_gen = u64::MAX;
        self.last_surf_size = (0, 0);
        self.pending_damage = None;
        self.force_redraw = true;
    }

    pub fn has_surface(&self) -> bool {
        self.surface != EGL_NO_SURFACE
    }

    /// Queries the real physical EGL surface dimensions `(width, height)`.
    pub fn query_surface_size(&self) -> Option<(u32, u32)> {
        if self.surface == EGL_NO_SURFACE {
            return None;
        }
        unsafe {
            let mut w: c_int = 0;
            let mut h: c_int = 0;
            (self.egl.query_surface)(self.display, self.surface, EGL_WIDTH, &mut w);
            (self.egl.query_surface)(self.display, self.surface, EGL_HEIGHT, &mut h);
            if w > 0 && h > 0 {
                Some((w as u32, h as u32))
            } else {
                None
            }
        }
    }

    unsafe fn clear_chrome_textures(&mut self) {
        self.cached_layers.clear();
        for (_, ct) in self.chrome_cache.drain() {
            (self.gl.delete_textures)(1, &ct.tex_id);
        }
    }

    unsafe fn build_blurred_backdrop(
        gl: &GlesApi,
        prog: &GlProgram,
        src_tex: c_uint,
        src_uv: (f32, f32, f32, f32),
        logical_w: u32,
        logical_h: u32,
    ) -> Option<c_uint> {
        let bw = (logical_w / 2).max(128) as c_int;
        let bh = (logical_h / 2).max(128) as c_int;
        let mut fbo: c_uint = 0;
        (gl.gen_framebuffers)(1, &mut fbo);
        let tex_a = create_configured_texture(gl);
        (gl.tex_image_2d)(GL_TEXTURE_2D, 0, GL_RGBA as c_int, bw, bh, 0, GL_RGBA, GL_UNSIGNED_BYTE, core::ptr::null());
        let tex_b = create_configured_texture(gl);
        (gl.tex_image_2d)(GL_TEXTURE_2D, 0, GL_RGBA as c_int, bw, bh, 0, GL_RGBA, GL_UNSIGNED_BYTE, core::ptr::null());

        const QUAD: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
        (gl.use_program)(prog.id);
        (gl.disable)(GL_BLEND);
        (gl.uniform_1i)(prog.u_tex, 0);
        (gl.uniform_2f)(prog.u_viewport, 1.0, 1.0);
        (gl.uniform_4f)(prog.u_rect, 0.0, 0.0, 1.0, 1.0);
        (gl.enable_vertex_attrib_array)(prog.a_pos as c_uint);
        (gl.vertex_attrib_pointer)(prog.a_pos as c_uint, 2, GL_FLOAT, 0, 0, QUAD.as_ptr() as *const c_void);
        (gl.viewport)(0, 0, bw, bh);

        // Pass 1: Half-res horizontal silky Gaussian blur (flipped Y for FBO orientation compatibility).
        (gl.bind_framebuffer)(GL_FRAMEBUFFER, fbo);
        (gl.framebuffer_texture_2d)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex_a, 0);
        if (gl.check_framebuffer_status)(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE {
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
            (gl.delete_framebuffers)(1, &fbo);
            (gl.delete_textures)(1, &tex_a);
            (gl.delete_textures)(1, &tex_b);
            return None;
        }
        (gl.active_texture)(GL_TEXTURE0);
        (gl.bind_texture)(GL_TEXTURE_2D, src_tex);
        (gl.uniform_4f)(prog.u_uv_rect, src_uv.0, src_uv.1, src_uv.2, src_uv.3);
        (gl.uniform_2f)(prog.u_blur_dir, 1.5 / bw as f32, 0.0);
        (gl.uniform_1i)(prog.u_swizzle, 4);
        (gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);

        // Pass 2: Half-res vertical silky Gaussian blur -> tex_b (preserves vibrant refraction).
        (gl.framebuffer_texture_2d)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex_b, 0);
        (gl.bind_texture)(GL_TEXTURE_2D, tex_a);
        (gl.uniform_4f)(prog.u_uv_rect, 0.0, 0.0, 1.0, 1.0);
        (gl.uniform_2f)(prog.u_blur_dir, 0.0, 1.5 / bh as f32);
        (gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);

        (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
        (gl.delete_framebuffers)(1, &fbo);
        (gl.delete_textures)(1, &tex_a);
        (gl.enable)(GL_BLEND);
        Some(tex_b)
    }

    fn ensure_wallpaper(
        &mut self,
        state: &DlCompositorState,
        rect: Rect,
        dark: bool,
        variant: u8,
    ) -> (c_uint, (f32, f32, f32, f32)) {
        if let Some(ref wc) = self.wallpaper_cache {
            if wc.logical_w == rect.width
                && wc.logical_h == rect.height
                && wc.dark == dark
                && wc.variant == variant
                && wc.revision == state.wallpaper_revision
            {
                return (wc.tex_id, wc.uv_rect);
            }
        }
        if let Some(old) = self.wallpaper_cache.take() {
            unsafe {
                (self.gl.delete_textures)(1, &old.tex_id);
                if let Some(bt) = old.blur_tex_id {
                    (self.gl.delete_textures)(1, &bt);
                }
            }
        }

        let photo = if variant == 0 {
            if dark {
                state.wallpaper_dark.as_ref()
            } else {
                state.wallpaper_light.as_ref()
            }
        } else {
            None
        };
        let (tex_id, uv_rect, adaptive_tint) = if let Some((pw, ph, rgba)) = photo {
            let tint = sample_adaptive_tint(rgba);
            let dst_aspect = rect.width.max(1) as f32 / rect.height.max(1) as f32;
            let src_aspect = (*pw).max(1) as f32 / (*ph).max(1) as f32;
            let uv = if src_aspect > dst_aspect {
                let uw = dst_aspect / src_aspect;
                ((1.0 - uw) * 0.5, 0.0, uw, 1.0)
            } else {
                let vh = src_aspect / dst_aspect;
                (0.0, (1.0 - vh) * 0.5, 1.0, vh)
            };
            let tex_id = unsafe {
                let tex_id = create_configured_texture(&self.gl);
                (self.gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
                (self.gl.tex_image_2d)(
                    GL_TEXTURE_2D,
                    0,
                    GL_RGBA as c_int,
                    *pw as c_int,
                    *ph as c_int,
                    0,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    rgba.as_ptr() as *const c_void,
                );
                tex_id
            };
            (tex_id, uv, tint)
        } else {
            let max_dim = 1280.0f32;
            let rw = rect.width.max(1) as f32;
            let rh = rect.height.max(1) as f32;
            let factor = (max_dim / rw.max(rh)).min(1.0);
            let cw = (rw * factor).round().max(64.0) as usize;
            let ch = (rh * factor).round().max(64.0) as usize;
            let mut canvas = dl_ui::Canvas::new(cw, ch, dl_ui::PixelFormat::RgbaPremul);
            canvas.draw_wallpaper_variant(Rect::new(0, 0, cw as u32, ch as u32), dark, variant);
            let tint = sample_adaptive_tint(canvas.as_bytes());
            let tex_id = unsafe {
                let tex_id = create_configured_texture(&self.gl);
                (self.gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
                (self.gl.tex_image_2d)(
                    GL_TEXTURE_2D,
                    0,
                    GL_RGBA as c_int,
                    canvas.width() as c_int,
                    canvas.height() as c_int,
                    0,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    canvas.as_bytes().as_ptr() as *const c_void,
                );
                tex_id
            };
            (tex_id, (0.0, 0.0, 1.0, 1.0), tint)
        };

        let blur_tex_id = self.program.as_ref().and_then(|prog| unsafe {
            Self::build_blurred_backdrop(&self.gl, prog, tex_id, uv_rect, rect.width, rect.height)
        });
        self.wallpaper_cache = Some(WallpaperCache {
            logical_w: rect.width,
            logical_h: rect.height,
            dark,
            variant,
            revision: state.wallpaper_revision,
            tex_id,
            uv_rect,
            blur_tex_id,
            adaptive_tint,
        });
        (tex_id, uv_rect)
    }

    fn rebuild_layers(&mut self, state: &DlCompositorState, scene: &[SceneCommand], buf_scale: i32) {
        self.cache_gen = self.cache_gen.wrapping_add(1);
        let cur_gen = self.cache_gen;
        let mut layers = Vec::new();
        let mut pending: Vec<&SceneCommand> = Vec::new();
        let mut pending_bbox: Option<Rect> = None;
        let flush_pending = |gl: &GlesApi,
                             chrome_cache: &mut HashMap<u64, ChromeTex>,
                             pending: &mut Vec<&SceneCommand>,
                             pending_bbox: &mut Option<Rect>,
                             layers: &mut Vec<CachedLayer>| {
            if pending.is_empty() {
                return;
            }
            if let Some((logical_pos, _, key)) = span_bounds_and_key(pending, buf_scale) {
                if let Some(hit) = chrome_cache.get_mut(&key) {
                    hit.last_used_gen = cur_gen;
                    layers.push(CachedLayer::Chrome {
                        logical_pos,
                        logical_size: hit.logical_size,
                        tex_id: hit.tex_id,
                    });
                } else if let Some(span) = rasterize_span_to_canvas(pending, buf_scale) {
                    unsafe {
                        (gl.active_texture)(GL_TEXTURE0);
                    let tex_id = create_configured_texture(gl);
                        (gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
                        (gl.tex_image_2d)(
                            GL_TEXTURE_2D,
                            0,
                            GL_RGBA as c_int,
                            span.canvas.width() as c_int,
                            span.canvas.height() as c_int,
                            0,
                            GL_RGBA,
                            GL_UNSIGNED_BYTE,
                            span.canvas.as_bytes().as_ptr() as *const c_void,
                        );
                        chrome_cache.insert(
                            key,
                            ChromeTex {
                                tex_id,
                                logical_size: span.logical_size,
                                last_used_gen: cur_gen,
                            },
                        );
                        layers.push(CachedLayer::Chrome {
                            logical_pos: span.logical_pos,
                            logical_size: span.logical_size,
                            tex_id,
                        });
                    }
                }
            }
            pending.clear();
            *pending_bbox = None;
        };

        for cmd in scene {
            match cmd {
                SceneCommand::Wallpaper { rect, dark, variant } => {
                    flush_pending(&self.gl, &mut self.chrome_cache, &mut pending, &mut pending_bbox, &mut layers);
                    let (tex_id, uv_rect) = self.ensure_wallpaper(state, *rect, *dark, *variant);
                    layers.push(CachedLayer::Wallpaper {
                        rect: *rect,
                        tex_id,
                        uv_rect,
                    });
                }
                SceneCommand::GlassBackdrop { rect, radius, surface } => {
                    flush_pending(&self.gl, &mut self.chrome_cache, &mut pending, &mut pending_bbox, &mut layers);
                    layers.push(CachedLayer::GlassBackdrop {
                        rect: *rect,
                        radius: *radius as f32,
                        surface: *surface,
                    });
                }
                SceneCommand::GradientRect {
                    rect,
                    top,
                    bottom,
                    border,
                    top_highlight,
                    radius,
                    shadow_spread,
                    shadow_offset_y,
                    shadow_alpha,
                } => {
                    // Render rounded boxes and ambient drop shadows directly on GPU to eliminate
                    // multi-MB CPU SDF rasterization & texture uploads during window resize/drag.
                    flush_pending(&self.gl, &mut self.chrome_cache, &mut pending, &mut pending_bbox, &mut layers);
                    layers.push(CachedLayer::GpuGradientRect {
                        rect: *rect,
                        top: *top,
                        bottom: *bottom,
                        border: *border,
                        top_highlight: *top_highlight,
                        radius: *radius as f32,
                        shadow_spread: *shadow_spread as f32,
                        shadow_offset_y: *shadow_offset_y as f32,
                        shadow_alpha: *shadow_alpha,
                    });
                }
                SceneCommand::RoundedRect { rect, color, border: None, radius: 0, blur_hint: false } => {
                    flush_pending(&self.gl, &mut self.chrome_cache, &mut pending, &mut pending_bbox, &mut layers);
                    layers.push(CachedLayer::GpuGradientRect {
                        rect: *rect,
                        top: *color,
                        bottom: *color,
                        border: None,
                        top_highlight: None,
                        radius: 0.0,
                        shadow_spread: 0.0,
                        shadow_offset_y: 0.0,
                        shadow_alpha: 0,
                    });
                }
                SceneCommand::WindowSurfaceSlot { window_id, dest, in_overview, .. } => {
                    flush_pending(&self.gl, &mut self.chrome_cache, &mut pending, &mut pending_bbox, &mut layers);
                    layers.push(CachedLayer::WindowSlot {
                        window_id: *window_id,
                        dest: *dest,
                        in_overview: *in_overview,
                    });
                }
                other => {
                    let r = match other {
                        SceneCommand::RoundedRect { rect, .. }
                        | SceneCommand::Text { rect, .. }
                        | SceneCommand::Icon { rect, .. }
                        | SceneCommand::ClockWidget { rect, .. } => Some(*rect),
                        SceneCommand::GradientRect { rect, shadow_spread, shadow_offset_y, .. } => {
                            let s = *shadow_spread as i32;
                            let oy = *shadow_offset_y as i32;
                            Some(Rect::new(
                                rect.x - s,
                                rect.y - s + oy.min(0),
                                rect.width + (s * 2) as u32,
                                rect.height + (s * 2 + oy.abs()) as u32,
                            ))
                        }
                        _ => None,
                    };
                    if let Some(cr) = r {
                        if let Some(bb) = pending_bbox {
                            let pad = 20i32;
                            let near = cr.x <= bb.right() + pad
                                && cr.right() >= bb.x - pad
                                && cr.y <= bb.bottom() + pad
                                && cr.bottom() >= bb.y - pad;
                            if !near {
                                flush_pending(&self.gl, &mut self.chrome_cache, &mut pending, &mut pending_bbox, &mut layers);
                            }
                        }
                        pending_bbox = Some(match pending_bbox {
                            None => cr,
                            Some(bb) => {
                                let x0 = bb.x.min(cr.x);
                                let y0 = bb.y.min(cr.y);
                                let x1 = bb.right().max(cr.right());
                                let y1 = bb.bottom().max(cr.bottom());
                                Rect::new(x0, y0, (x1 - x0).max(0) as u32, (y1 - y0).max(0) as u32)
                            }
                        });
                    }
                    pending.push(other);
                }
            }
        }
        flush_pending(&self.gl, &mut self.chrome_cache, &mut pending, &mut pending_bbox, &mut layers);
        // Evict stale unused GPU chrome textures cleanly (keep recent spans for smooth drag/toggle).
        let gl = &self.gl;
        if self.chrome_cache.len() > 64 {
            self.chrome_cache.retain(|_, ct| {
                let keep = cur_gen.saturating_sub(ct.last_used_gen) <= 2;
                if !keep {
                    unsafe {
                        (gl.delete_textures)(1, &ct.tex_id);
                    }
                }
                keep
            });
        } else {
            self.chrome_cache.retain(|_, ct| {
                let keep = cur_gen.saturating_sub(ct.last_used_gen) <= 12;
                if !keep {
                    unsafe {
                        (gl.delete_textures)(1, &ct.tex_id);
                    }
                }
                keep
            });
        }
        self.cached_layers = layers;
    }

    unsafe fn draw_quad(
        gl: &GlesApi,
        prog: &GlProgram,
        tex_id: c_uint,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        swizzle: c_int,
    ) {
        Self::draw_quad_uv(gl, prog, tex_id, x, y, w, h, 1.0, 0.0, 1.0, swizzle);
    }

    unsafe fn draw_quad_uv(
        gl: &GlesApi,
        prog: &GlProgram,
        tex_id: c_uint,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        u1: f32,
        v0: f32,
        v1: f32,
        swizzle: c_int,
    ) {
        (gl.active_texture)(GL_TEXTURE0);
        (gl.bind_texture)(GL_TEXTURE_2D, tex_id);
        (gl.uniform_4f)(prog.u_rect, x, y, w, h);
        (gl.uniform_4f)(prog.u_uv_rect, 0.0, v0, u1, v1 - v0);
        (gl.uniform_1i)(prog.u_swizzle, swizzle);
        (gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
    }

    /// Uploads dirty buffers for `surface` (and subsurfaces) and draws them.
    /// Returns the logical bounding box `[x0, y0, x1, y1]` of any surface uploaded/imported
    /// on this call, or `None` when every surface hit its cached texture.
    unsafe fn upload_and_draw_surface(
        &mut self,
        surface: &WlSurface,
        base_x: f32,
        base_y: f32,
        scale: f32,
        corner_radius: f32,
        clip_dest: Option<Rect>,
        revisions: &HashMap<ObjectId, u64>,
        seen: &mut HashSet<ObjectId>,
    ) -> Option<[f32; 4]> {
        let root_id = surface.id();
        let mut nodes: Vec<(WlSurface, i32, i32)> = Vec::new();
        with_surface_tree_downward(
            surface,
            (0i32, 0i32),
            |_, _, parent_loc| TraversalAction::DoChildren(*parent_loc),
            |s, states, parent_loc| {
                let off = states
                    .cached_state
                    .get::<SubsurfaceCachedState>()
                    .current()
                    .location;
                let loc = (parent_loc.0 + off.x, parent_loc.1 + off.y);
                nodes.push((s.clone(), loc.0, loc.1));
            },
            |_, _, _| true,
        );

        let prog = match self.program {
            Some(ref p) => p,
            None => return None,
        };
        let mut drawn: Vec<DrawnSurface> = Vec::new();

        for (surf, ox, oy) in nodes {
            let obj_id = surf.id();
            let is_root = obj_id == root_id;
            let rev = revisions.get(&obj_id).copied().unwrap_or(0);
            let cache_hit = self.window_textures.get(&obj_id).and_then(|wt| {
                if wt.revision != rev {
                    return None;
                }
                let matches = if rev != 0 {
                    true
                } else {
                    // Guard rev == 0 against per-frame re-upload churn when the already-uploaded
                    // texture has valid dimensions and still matches the attached buffer ID.
                    wt.width > 0.0
                        && wt.height > 0.0
                        && with_states(&surf, |states| {
                            states
                                .data_map
                                .get::<RendererSurfaceStateUserData>()
                                .and_then(|rs| rs.lock().ok())
                                .and_then(|guard| guard.buffer().map(|b| b.id()))
                                .is_some_and(|bid| wt.buffer_id.as_ref() == Some(&bid))
                        })
                };
                matches.then_some(DrawnSurface {
                    tex_id: wt.tex_id,
                    x: base_x + (ox as f32) * scale,
                    y: base_y + (oy as f32) * scale,
                    w: wt.width * scale,
                    h: wt.height * scale,
                    swizzle: wt.swizzle,
                    y_inverted: wt.y_inverted,
                    is_root,
                    uploaded: false,
                })
            });
            if let Some(item) = cache_hit {
                seen.insert(obj_id);
                drawn.push(item);
                continue;
            }
            let uploaded = with_states(&surf, |states| {
                let vp = states.cached_state.get::<ViewportCachedState>().current().clone();
                let Some(rs) = states.data_map.get::<RendererSurfaceStateUserData>() else {
                    return None;
                };
                let Ok(guard) = rs.lock() else {
                    return None;
                };
                let Some(buf) = guard.buffer() else {
                    return None;
                };
                let buf_id = buf.id();
                let buf_scale = guard.buffer_scale().max(1) as f32;

                // 1. Zero-copy DMA-BUF GPU import path (no CPU readback or memcpy).
                if let (Some(api), Ok(dmabuf)) = (self.dmabuf_api.as_ref(), get_dmabuf(buf)) {
                    if api.caps.dmabuf_import {
                        let dsz = dmabuf.size();
                        let y_inverted = dmabuf.y_inverted();
                        let fourcc = dmabuf.format().code as u32;
                        let opaque = matches!(
                            fourcc,
                            0x3432_5258 /* XRGB8888 */ | 0x3432_4258 /* XBGR8888 */
                        );
                        let wt = self
                            .window_textures
                            .entry(obj_id.clone())
                            .or_insert_with(|| WindowTex {
                                tex_id: create_configured_texture(&self.gl),
                                egl_image: core::ptr::null_mut(),
                                revision: u64::MAX,
                                width: 0.0,
                                height: 0.0,
                                tex_size: (0, 0),
                                swizzle: if opaque { 9 } else { 8 },
                                y_inverted,
                                buffer_id: Some(buf_id.clone()),
                            });
                        if !wt.egl_image.is_null() {
                            api.destroy_image(self.display, wt.egl_image);
                            wt.egl_image = core::ptr::null_mut();
                        }
                        // Smithay 0.7's `Dmabuf` does not expose an explicit acquire fence FD
                        // (only implicit reservation fences via `DmabufSource`), so DMA-BUF
                        // imports use implicit sync (`acquire_fence_fd: None`). Explicit native
                        // `sync_file` fences apply only to the `AHardwareBuffer` import path.
                        if let Ok(img) = api.import_dmabuf_into_texture(
                            self.display,
                            dmabuf,
                            wt.tex_id,
                            self.gl.bind_texture,
                            None,
                        ) {
                            let (mut lw, mut lh) = (dsz.w as f32 / buf_scale, dsz.h as f32 / buf_scale);
                            if let Some(dst) = vp.dst {
                                if dst.w > 0 && dst.h > 0 {
                                    lw = dst.w as f32;
                                    lh = dst.h as f32;
                                }
                            } else if let Some(src) = vp.src {
                                if src.size.w > 0.0 && src.size.h > 0.0 {
                                    lw = src.size.w as f32;
                                    lh = src.size.h as f32;
                                }
                            }
                            wt.egl_image = img;
                            wt.revision = rev;
                            wt.width = lw;
                            wt.height = lh;
                            wt.tex_size = (dsz.w, dsz.h);
                            wt.swizzle = if opaque { 9 } else { 8 };
                            wt.y_inverted = y_inverted;
                            wt.buffer_id = Some(buf_id);
                            self.metrics.zero_copy_imports =
                                self.metrics.zero_copy_imports.saturating_add(1);
                            self.metrics
                                .flow
                                .record(BufferFlowStage::AppToCompositor, true, 0);
                            return Some(DrawnSurface {
                                tex_id: wt.tex_id,
                                x: base_x + (ox as f32) * scale,
                                y: base_y + (oy as f32) * scale,
                                w: lw * scale,
                                h: lh * scale,
                                swizzle: wt.swizzle,
                                y_inverted: wt.y_inverted,
                                is_root,
                                uploaded: true,
                            });
                        }
                    }
                }

                // 2. Fallback: wl_shm buffer upload path.
                let res = with_buffer_contents(buf, |ptr, len, data| {
                    let swizzle = match data.format {
                        ShmFormat::Argb8888 => 1,
                        ShmFormat::Xrgb8888 => 2,
                        _ => return None,
                    };
                    if data.width <= 0 || data.height <= 0 || data.stride < data.width * 4 {
                        return None;
                    }
                    let start = data.offset.max(0) as usize;
                    let row_bytes = (data.width as usize) * 4;
                    let stride = data.stride as usize;
                    let needed = start.checked_add(stride.checked_mul(data.height as usize)?)?;
                    if needed > len || ptr.is_null() {
                        return None;
                    }
                    let wt = self
                        .window_textures
                        .entry(obj_id.clone())
                        .or_insert_with(|| WindowTex {
                            tex_id: create_configured_texture(&self.gl),
                            egl_image: core::ptr::null_mut(),
                            revision: u64::MAX,
                            width: 0.0,
                            height: 0.0,
                            tex_size: (0, 0),
                            swizzle,
                            y_inverted: false,
                            buffer_id: Some(buf_id.clone()),
                        });
                    if !wt.egl_image.is_null() {
                        if let Some(ref api) = self.dmabuf_api {
                            api.destroy_image(self.display, wt.egl_image);
                        }
                        wt.egl_image = core::ptr::null_mut();
                    }
                    let tex_id = wt.tex_id;
                    let prev_tex_size = wt.tex_size;
                    let is_resize = prev_tex_size != (data.width, data.height);
                    if is_resize {
                        if let Some(get_err) = self.gl.get_error {
                            for _ in 0..8 {
                                if get_err() == GL_NO_ERROR {
                                    break;
                                }
                            }
                        }
                    }
                    (self.gl.bind_texture)(GL_TEXTURE_2D, tex_id);
                    (self.gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
                    if stride == row_bytes {
                        (self.gl.tex_image_2d)(
                            GL_TEXTURE_2D,
                            0,
                            GL_RGBA as c_int,
                            data.width,
                            data.height,
                            0,
                            GL_RGBA,
                            GL_UNSIGNED_BYTE,
                            ptr.add(start) as *const c_void,
                        );
                        self.metrics.flow.record(
                            BufferFlowStage::AppToCompositor,
                            false,
                            (row_bytes * data.height as usize) as u64,
                        );
                    } else if self.is_gles3 && stride % 4 == 0 {
                        // Zero-copy CPU unpack on GLES3+: avoid tight_scratch row-by-row memcpy.
                        (self.gl.pixel_store_i)(GL_UNPACK_ROW_LENGTH, (stride / 4) as c_int);
                        (self.gl.tex_image_2d)(
                            GL_TEXTURE_2D,
                            0,
                            GL_RGBA as c_int,
                            data.width,
                            data.height,
                            0,
                            GL_RGBA,
                            GL_UNSIGNED_BYTE,
                            ptr.add(start) as *const c_void,
                        );
                        (self.gl.pixel_store_i)(GL_UNPACK_ROW_LENGTH, 0);
                        self.metrics.flow.record(
                            BufferFlowStage::AppToCompositor,
                            false,
                            (row_bytes * data.height as usize) as u64,
                        );
                    } else {
                        let tight_len = row_bytes * (data.height as usize);
                        self.tight_scratch.resize(tight_len, 0);
                        for row in 0..(data.height as usize) {
                            let src = ptr.add(start + row * stride);
                            let dst = self.tight_scratch.as_mut_ptr().add(row * row_bytes);
                            core::ptr::copy_nonoverlapping(src, dst, row_bytes);
                        }
                        (self.gl.tex_image_2d)(
                            GL_TEXTURE_2D,
                            0,
                            GL_RGBA as c_int,
                            data.width,
                            data.height,
                            0,
                            GL_RGBA,
                            GL_UNSIGNED_BYTE,
                            self.tight_scratch.as_ptr() as *const c_void,
                        );
                        self.metrics.flow.record(
                            BufferFlowStage::AppToCompositor,
                            false,
                            tight_len as u64,
                        );
                    }
                    if is_resize {
                        if let Some(get_err) = self.gl.get_error {
                            let err = get_err();
                            if err != GL_NO_ERROR {
                                eprintln!(
                                    "dl-platform-android: glTexImage2D resize failed for surface {:?} ({}x{} -> {}x{}, stride={}): GL err=0x{err:x}",
                                    obj_id, prev_tex_size.0, prev_tex_size.1, data.width, data.height, data.stride
                                );
                                return None;
                            }
                        }
                    }
                    self.metrics.cpu_shm_uploads = self.metrics.cpu_shm_uploads.saturating_add(1);
                    // Apply wp_viewporter destination/source size so fractional-scale clients render 1:1 native.
                    let (mut lw, mut lh) = ((data.width as f32) / buf_scale, (data.height as f32) / buf_scale);
                    if let Some(dst) = vp.dst {
                        if dst.w > 0 && dst.h > 0 {
                            lw = dst.w as f32;
                            lh = dst.h as f32;
                        }
                    } else if let Some(src) = vp.src {
                        if src.size.w > 0.0 && src.size.h > 0.0 {
                            lw = src.size.w as f32;
                            lh = src.size.h as f32;
                        }
                    }
                    wt.revision = rev;
                    wt.width = lw;
                    wt.height = lh;
                    wt.tex_size = (data.width, data.height);
                    wt.swizzle = swizzle;
                    wt.y_inverted = false;
                    wt.buffer_id = Some(buf_id);
                    Some(DrawnSurface {
                        tex_id,
                        x: base_x + (ox as f32) * scale,
                        y: base_y + (oy as f32) * scale,
                        w: lw * scale,
                        h: lh * scale,
                        swizzle,
                        y_inverted: false,
                        is_root,
                        uploaded: true,
                    })
                });
                res.ok().flatten()
            });
            if let Some(item) = uploaded {
                seen.insert(obj_id);
                drawn.push(item);
            }
        }

        let mut uploaded_bbox: Option<[f32; 4]> = None;
        for item in drawn {
            let (dw, dh, u1, v_clip) = if let Some(clip) = clip_dest {
                if item.uploaded
                    && item.is_root
                    && ((clip.width as f32 - item.w).abs() > 1.0
                        || (clip.height as f32 - item.h).abs() > 1.0)
                {
                    let dest_exceeds =
                        clip.width as f32 > item.w + 1.0 || clip.height as f32 > item.h + 1.0;
                    eprintln!(
                        "dl-platform-android: surface size mismatch after upload (tex_id={}): surface={:.1}x{:.1} dest={}x{} dest_exceeds={dest_exceeds}",
                        item.tex_id, item.w, item.h, clip.width, clip.height,
                    );
                }
                let cw = item.w.min(clip.width as f32).max(1.0);
                let ch = item.h.min(clip.height as f32).max(1.0);
                (
                    cw,
                    ch,
                    (cw / item.w.max(1.0)).clamp(0.0, 1.0),
                    (ch / item.h.max(1.0)).clamp(0.0, 1.0),
                )
            } else {
                (item.w, item.h, 1.0, 1.0)
            };
            if item.uploaded {
                let r = [item.x, item.y, item.x + dw, item.y + dh];
                uploaded_bbox = Some(match uploaded_bbox {
                    None => r,
                    Some(b) => [b[0].min(r[0]), b[1].min(r[1]), b[2].max(r[2]), b[3].max(r[3])],
                });
            }
            let rounded_swizzle = if corner_radius > 0.5 && (item.swizzle == 1 || item.swizzle == 2) {
                (self.gl.uniform_2f)(prog.u_rect_size, dw, dh);
                (self.gl.uniform_1f)(prog.u_radius, corner_radius * scale);
                item.swizzle + 5
            } else if corner_radius > 0.5 && (item.swizzle == 8 || item.swizzle == 9) {
                (self.gl.uniform_2f)(prog.u_rect_size, dw, dh);
                (self.gl.uniform_1f)(prog.u_radius, corner_radius * scale);
                item.swizzle
            } else {
                item.swizzle
            };
            let (v0, v1) = resolve_v_range(v_clip, item.y_inverted);
            Self::draw_quad_uv(
                &self.gl,
                prog,
                item.tex_id,
                item.x,
                item.y,
                dw,
                dh,
                u1,
                v0,
                v1,
                rounded_swizzle,
            );
        }
        uploaded_bbox
    }

    /// Composites `dl-shell` chrome and real Wayland client windows onto the attached EGL surface.
    /// Returns `Ok(false)` immediately without touching GL/EGL when nothing changed since the last frame.
    pub fn render_scene(&mut self, state: &DlCompositorState) -> Result<bool, String> {
        if self.surface == EGL_NO_SURFACE {
            return Ok(false);
        }
        if !self.ahb_textures.is_empty() {
            let dead: Vec<WindowId> = self
                .ahb_textures
                .keys()
                .copied()
                .filter(|wid| state.wm.window(*wid).is_none())
                .collect();
            if let Some(ref api) = self.dmabuf_api {
                for wid in dead {
                    if let Some(old) = self.ahb_textures.remove(&wid) {
                        unsafe {
                            api.destroy_ahb_raw(self.display, old, self.gl.delete_textures);
                        }
                    }
                }
            }
        }
        let (vw, vh) = unsafe {
            let mut surf_w: c_int = 0;
            let mut surf_h: c_int = 0;
            (self.egl.query_surface)(self.display, self.surface, EGL_WIDTH, &mut surf_w);
            (self.egl.query_surface)(self.display, self.surface, EGL_HEIGHT, &mut surf_h);
            (surf_w.max(1), surf_h.max(1))
        };
        let surf_resized = (vw, vh) != self.last_surf_size;
        let scale = state.output.current_scale().fractional_scale() as f32;
        let buf_scale = scale.ceil().clamp(1.0, 4.0) as i32;
        let scene = state.build_backdrop_and_windows_scene();
        let scene_changed = scene != self.last_scene || buf_scale != self.last_buf_scale;
        let effective_blur = state.shell.blur_enabled && !state.shell.quick_settings.power_saver;
        let opacity_changed = state.shell.glass_opacity_pct != self.last_glass_opacity
            || effective_blur != self.last_blur_enabled;
        let surface_changed = state.surface_revision != self.last_surface_revision;
        let wp_changed = state.wallpaper_revision != self.last_wallpaper_revision;
        let kit_gen = state.shell_chrome_generation();
        let kit_changed = kit_gen != self.last_kit_gen;
        if !self.force_redraw && !surf_resized && !scene_changed && !opacity_changed && !surface_changed && !wp_changed && !kit_changed {
            self.metrics.record_idle_skip();
            return Ok(false);
        }
        let force_full_damage = self.force_redraw
            || surf_resized
            || scene_changed
            || opacity_changed
            || wp_changed
            || !self.has_buffer_age;
        self.pending_damage = if force_full_damage {
            Some([0, 0, vw, vh])
        } else {
            None
        };
        let frame_start = std::time::Instant::now();
        if scene_changed || wp_changed {
            self.rebuild_layers(state, &scene, buf_scale);
            self.last_scene = scene;
            self.last_buf_scale = buf_scale;
        }
        self.last_glass_opacity = state.shell.glass_opacity_pct;
        self.last_blur_enabled = effective_blur;
        self.last_surface_revision = state.surface_revision;
        self.last_wallpaper_revision = state.wallpaper_revision;
        self.last_kit_gen = kit_gen;
        self.last_surf_size = (vw, vh);
        self.force_redraw = false;
        self.clear_color = to_clear_rgba(state.shell.tokens().background);

        let logical_w = state.output_info.logical_size.width.max(1) as f32;
        let logical_h = state.output_info.logical_size.height.max(1) as f32;
        let px_scale_x = vw as f32 / logical_w;
        let px_scale_y = vh as f32 / logical_h;

        unsafe {
            (self.gl.viewport)(0, 0, vw, vh);
            (self.gl.clear_color)(
                self.clear_color.0,
                self.clear_color.1,
                self.clear_color.2,
                self.clear_color.3,
            );
            (self.gl.clear)(GL_COLOR_BUFFER_BIT);
            (self.gl.enable)(GL_BLEND);
            (self.gl.blend_func)(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);

            let Some(ref prog) = self.program else {
                return Err(String::from("GLES2 shader program not initialized"));
            };
            (self.gl.use_program)(prog.id);
            (self.gl.uniform_1i)(prog.u_tex, 0);
            (self.gl.uniform_2f)(prog.u_viewport, logical_w, logical_h);

            const QUAD: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
            (self.gl.enable_vertex_attrib_array)(prog.a_pos as c_uint);
            (self.gl.vertex_attrib_pointer)(
                prog.a_pos as c_uint,
                2,
                GL_FLOAT,
                0,
                0,
                QUAD.as_ptr() as *const c_void,
            );

            let sharp_wp = self.wallpaper_cache.as_ref().map(|wc| (wc.tex_id, wc.uv_rect, wc.blur_tex_id, wc.adaptive_tint));
            let is_dark = state.shell.theme_mode == ThemeMode::Dark;
            let top_hl = if is_dark { 0.09f32 } else { 0.36f32 };
            let mut seen_surfaces: HashSet<ObjectId> = HashSet::new();
            let layer_count = self.cached_layers.len();
            for i in 0..layer_count {
                match self.cached_layers[i] {
                    CachedLayer::Wallpaper { rect, tex_id, uv_rect } => {
                        let Some(ref prog) = self.program else { break };
                        (self.gl.active_texture)(GL_TEXTURE0);
                        (self.gl.bind_texture)(GL_TEXTURE_2D, tex_id);
                        (self.gl.uniform_4f)(prog.u_rect, rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32);
                        (self.gl.uniform_4f)(prog.u_uv_rect, uv_rect.0, uv_rect.1, uv_rect.2, uv_rect.3);
                        (self.gl.uniform_1i)(prog.u_swizzle, 5);
                        (self.gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
                    }
                    CachedLayer::GlassBackdrop { rect, radius, surface } => {
                        if let Some((sharp_tex, sharp_uv, blur_opt, at)) = sharp_wp {
                            let Some(ref prog) = self.program else { break };
                            let tint = glass_surface_tint(
                                surface,
                                is_dark,
                                state.shell.glass_opacity_pct,
                            );
                            let blur_mix = if effective_blur && blur_opt.is_some() {
                                let t = (state.shell.glass_opacity_pct.clamp(10, 100) as f32) / 100.0;
                                0.25 + 0.75 * t
                            } else {
                                0.0
                            };
                            (self.gl.active_texture)(GL_TEXTURE0);
                            (self.gl.bind_texture)(GL_TEXTURE_2D, blur_opt.unwrap_or(sharp_tex));
                            (self.gl.uniform_1i)(prog.u_tex, 0);
                            (self.gl.active_texture)(GL_TEXTURE1);
                            (self.gl.bind_texture)(GL_TEXTURE_2D, sharp_tex);
                            (self.gl.uniform_1i)(prog.u_sharp_tex, 1);
                            (self.gl.uniform_4f)(prog.u_sharp_uv, sharp_uv.0, sharp_uv.1, sharp_uv.2, sharp_uv.3);
                            (self.gl.uniform_1f)(prog.u_blur_mix, blur_mix);
                            (self.gl.uniform_1f)(prog.u_top_hl, top_hl);
                            (self.gl.uniform_4f)(prog.u_adaptive_tint, at.0, at.1, at.2, at.3);
                            (self.gl.uniform_4f)(prog.u_rect, rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32);
                            (self.gl.uniform_4f)(prog.u_uv_rect, 0.0, 0.0, 1.0, 1.0);
                            (self.gl.uniform_2f)(prog.u_rect_size, rect.width as f32, rect.height as f32);
                            (self.gl.uniform_1f)(prog.u_radius, radius);
                            (self.gl.uniform_4f)(prog.u_tint, tint.0, tint.1, tint.2, tint.3);
                            (self.gl.uniform_1i)(prog.u_swizzle, 3);
                            (self.gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
                            (self.gl.active_texture)(GL_TEXTURE0);
                        }
                    }
                    CachedLayer::GpuGradientRect {
                        rect,
                        top,
                        bottom,
                        border,
                        top_highlight,
                        radius,
                        shadow_spread,
                        shadow_offset_y,
                        shadow_alpha,
                    } => {
                        let Some(ref prog) = self.program else { break };
                        let rx = (rect.x as f32 * px_scale_x).round() / px_scale_x;
                        let ry = (rect.y as f32 * px_scale_y).round() / px_scale_y;
                        let rw = rect.width.max(1) as f32;
                        let rh = rect.height.max(1) as f32;
                        if shadow_spread > 0.5 && shadow_alpha > 0 {
                            let pad = shadow_spread.ceil();
                            let oy = shadow_offset_y;
                            let sx0 = rx - pad;
                            let sy0 = (ry + oy - pad).min(ry - pad);
                            let sx1 = rx + rw + pad;
                            let sy1 = (ry + rh + oy + pad).max(ry + rh + pad);
                            (self.gl.uniform_4f)(prog.u_rect, sx0, sy0, (sx1 - sx0).max(1.0), (sy1 - sy0).max(1.0));
                            (self.gl.uniform_4f)(prog.u_uv_rect, 0.0, 0.0, 1.0, 1.0);
                            (self.gl.uniform_2f)(prog.u_rect_size, rw, rh);
                            (self.gl.uniform_1f)(prog.u_radius, radius);
                            (self.gl.uniform_4f)(prog.u_sharp_uv, rx, ry, shadow_spread, oy);
                            (self.gl.uniform_4f)(
                                prog.u_tint,
                                4.0 / 255.0,
                                8.0 / 255.0,
                                18.0 / 255.0,
                                shadow_alpha as f32 / 255.0,
                            );
                            (self.gl.uniform_1i)(prog.u_swizzle, 11);
                            (self.gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
                        }
                        (self.gl.uniform_4f)(prog.u_rect, rx, ry, rw, rh);
                        (self.gl.uniform_4f)(prog.u_uv_rect, 0.0, 0.0, 1.0, 1.0);
                        (self.gl.uniform_2f)(prog.u_rect_size, rw, rh);
                        (self.gl.uniform_1f)(prog.u_radius, radius);
                        (self.gl.uniform_4f)(
                            prog.u_tint,
                            top.r as f32 / 255.0,
                            top.g as f32 / 255.0,
                            top.b as f32 / 255.0,
                            top.a as f32 / 255.0,
                        );
                        (self.gl.uniform_4f)(
                            prog.u_adaptive_tint,
                            bottom.r as f32 / 255.0,
                            bottom.g as f32 / 255.0,
                            bottom.b as f32 / 255.0,
                            bottom.a as f32 / 255.0,
                        );
                        if let Some(bc) = border {
                            (self.gl.uniform_4f)(
                                prog.u_sharp_uv,
                                bc.r as f32 / 255.0,
                                bc.g as f32 / 255.0,
                                bc.b as f32 / 255.0,
                                bc.a as f32 / 255.0,
                            );
                            (self.gl.uniform_1f)(prog.u_blur_mix, 1.0);
                        } else {
                            (self.gl.uniform_1f)(prog.u_blur_mix, 0.0);
                        }
                        let hl_a = top_highlight.map(|c| c.a as f32 / 255.0).unwrap_or(0.0);
                        (self.gl.uniform_1f)(prog.u_top_hl, hl_a);
                        (self.gl.uniform_1i)(prog.u_swizzle, 10);
                        (self.gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
                    }
                    CachedLayer::Chrome { logical_pos, logical_size, tex_id } => {
                        let Some(ref prog) = self.program else { break };
                        // Snap chrome textures to exact physical pixels to prevent fractional subpixel blur.
                        let sx = (logical_pos.0 as f32 * px_scale_x).round() / px_scale_x;
                        let sy = (logical_pos.1 as f32 * px_scale_y).round() / px_scale_y;
                        Self::draw_quad(
                            &self.gl,
                            prog,
                            tex_id,
                            sx,
                            sy,
                            logical_size.0 as f32,
                            logical_size.1 as f32,
                            0,
                        );
                    }
                    CachedLayer::WindowSlot { window_id, dest, in_overview } => {
                        let radius = if in_overview {
                            0.0
                        } else {
                            state.shell.tokens().radius_window as f32
                        };
                        // Snap client surface origin to physical pixels for razor-sharp glyphs & 1px lines.
                        let wx = (dest.x as f32 * px_scale_x).round() / px_scale_x;
                        let wy = (dest.y as f32 * px_scale_y).round() / px_scale_y;
                        // Priority 1: zero-copy AHardwareBuffer imported over `ahb-bridge.sock`.
                        if let Some(tex) = self.ahb_textures.get(&window_id) {
                            if let Some(ref prog) = self.program {
                                let dw = dest.width.max(1) as f32;
                                let dh = dest.height.max(1) as f32;
                                (self.gl.uniform_2f)(prog.u_rect_size, dw, dh);
                                (self.gl.uniform_1f)(prog.u_radius, radius);
                                let swizzle = if tex.opaque { 9 } else { 8 };
                                Self::draw_quad_uv(
                                    &self.gl,
                                    prog,
                                    tex.tex_id,
                                    wx,
                                    wy,
                                    dw,
                                    dh,
                                    1.0,
                                    0.0,
                                    1.0,
                                    swizzle,
                                );
                            }
                        } else if let Some(win) = state.window_element(window_id) {
                            if let Some(top) = win.toplevel() {
                                let draw_scale = if in_overview {
                                    let base_w = state
                                        .wm
                                        .window(window_id)
                                        .map(|w| w.geometry.width)
                                        .unwrap_or(dest.width)
                                        .max(1) as f32;
                                    let base_h = state
                                        .wm
                                        .window(window_id)
                                        .map(|w| w.geometry.height)
                                        .unwrap_or(dest.height)
                                        .max(1) as f32;
                                    (dest.width as f32 / base_w)
                                        .min(dest.height as f32 / base_h)
                                        .clamp(0.1, 1.0)
                                } else {
                                    1.0
                                };
                                let wl_surf = top.wl_surface().clone();
                                if let Some(b) = self.upload_and_draw_surface(
                                    &wl_surf,
                                    wx,
                                    wy,
                                    draw_scale,
                                    radius,
                                    if in_overview { None } else { Some(dest) },
                                    &state.surface_revisions,
                                    &mut seen_surfaces,
                                ) {
                                    if !force_full_damage {
                                        let ix0 = b[0].floor() as i32;
                                        let iy0 = b[1].floor() as i32;
                                        let ix1 = b[2].ceil() as i32;
                                        let iy1 = b[3].ceil() as i32;
                                        let dirty = Rect::new(
                                            ix0,
                                            iy0,
                                            (ix1 - ix0).max(0) as u32,
                                            (iy1 - iy0).max(0) as u32,
                                        );
                                        if let Some(d) = logical_rect_to_px_damage(
                                            dirty, px_scale_x, px_scale_y, vw, vh, 2,
                                        ) {
                                            self.pending_damage =
                                                union_damage_rect(self.pending_damage, d);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Composite unified DLKit-backed Shell chrome (Top Bar, Dock, active overlay)
            // matching Linux EglPresenter and DRM/KMS backends (`T5.4`), reusing persistent
            // GL textures per slot keyed by O(1) structural `shell_chrome_generation()`
            // (zero full-buffer pixel hashing, zero redundant GPU uploads).
            let gen = state.shell_chrome_generation();
            let all_cached = self.kit_layer_textures[0].is_some_and(|(_, _, g)| g == gen)
                && self.kit_layer_textures[1].is_some_and(|(_, _, g)| g == gen)
                && self.kit_layer_textures[2].is_none_or(|(_, _, g)| g == gen);
            let kit_layers = if all_cached {
                None
            } else {
                Some(state.build_shell_kit_layers())
            };
            if let Some(ref prog) = self.program {
                let gl = &self.gl;
                if let Some(kl) = kit_layers {
                    let slots = [
                        Some(kl.top_bar),
                        Some(kl.dock),
                        kl.overlay,
                    ];
                    for (slot_idx, opt_layer) in slots.into_iter().enumerate() {
                        let Some((layer_rect, layer_canvas)) = opt_layer else {
                            if let Some((old_tex, old_rect, _)) = self.kit_layer_textures[slot_idx].take() {
                                if !force_full_damage {
                                    if let Some(d) = logical_rect_to_px_damage(
                                        old_rect, px_scale_x, px_scale_y, vw, vh, 2,
                                    ) {
                                        self.pending_damage =
                                            union_damage_rect(self.pending_damage, d);
                                    }
                                }
                                (gl.delete_textures)(1, &old_tex);
                            }
                            continue;
                        };
                        if layer_rect.width == 0 || layer_canvas.width() == 0 || layer_canvas.height() == 0 || layer_rect.height == 0 {
                            continue;
                        }
                        let lw = layer_canvas.width();
                        let lh = layer_canvas.height();
                        let tex_id = match self.kit_layer_textures[slot_idx] {
                            Some((existing, er, egen))
                                if er.width == layer_rect.width && er.height == layer_rect.height && egen == kl.generation =>
                            {
                                if !force_full_damage && er != layer_rect {
                                    for r in [er, layer_rect] {
                                        if let Some(d) = logical_rect_to_px_damage(
                                            r, px_scale_x, px_scale_y, vw, vh, 2,
                                        ) {
                                            self.pending_damage =
                                                union_damage_rect(self.pending_damage, d);
                                        }
                                    }
                                }
                                self.kit_layer_textures[slot_idx] = Some((existing, layer_rect, kl.generation));
                                existing
                            }
                            Some((existing, er, _)) => {
                                if !force_full_damage {
                                    for r in [er, layer_rect] {
                                        if let Some(d) = logical_rect_to_px_damage(
                                            r, px_scale_x, px_scale_y, vw, vh, 2,
                                        ) {
                                            self.pending_damage =
                                                union_damage_rect(self.pending_damage, d);
                                        }
                                    }
                                }
                                (gl.active_texture)(GL_TEXTURE0);
                                (gl.bind_texture)(GL_TEXTURE_2D, existing);
                                (gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
                                if let Some(sub) = gl.tex_sub_image_2d.filter(|_| {
                                    er.width == layer_rect.width && er.height == layer_rect.height
                                }) {
                                    sub(
                                        GL_TEXTURE_2D,
                                        0,
                                        0,
                                        0,
                                        lw as c_int,
                                        lh as c_int,
                                        GL_RGBA,
                                        GL_UNSIGNED_BYTE,
                                        layer_canvas.as_bytes().as_ptr() as *const c_void,
                                    );
                                } else {
                                    (gl.tex_image_2d)(
                                        GL_TEXTURE_2D,
                                        0,
                                        GL_RGBA as c_int,
                                        lw as c_int,
                                        lh as c_int,
                                        0,
                                        GL_RGBA,
                                        GL_UNSIGNED_BYTE,
                                        layer_canvas.as_bytes().as_ptr() as *const c_void,
                                    );
                                }
                                self.kit_layer_textures[slot_idx] = Some((existing, layer_rect, kl.generation));
                                existing
                            }
                            None => {
                                if !force_full_damage {
                                    if let Some(d) = logical_rect_to_px_damage(
                                        layer_rect, px_scale_x, px_scale_y, vw, vh, 2,
                                    ) {
                                        self.pending_damage =
                                            union_damage_rect(self.pending_damage, d);
                                    }
                                }
                                (gl.active_texture)(GL_TEXTURE0);
                                let fresh = create_configured_texture(gl);
                                (gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
                                (gl.tex_image_2d)(
                                    GL_TEXTURE_2D,
                                    0,
                                    GL_RGBA as c_int,
                                    lw as c_int,
                                    lh as c_int,
                                    0,
                                    GL_RGBA,
                                    GL_UNSIGNED_BYTE,
                                    layer_canvas.as_bytes().as_ptr() as *const c_void,
                                );
                                self.kit_layer_textures[slot_idx] = Some((fresh, layer_rect, kl.generation));
                                fresh
                            }
                        };
                        let sx = (layer_rect.x as f32 * px_scale_x).round() / px_scale_x;
                        let sy = (layer_rect.y as f32 * px_scale_y).round() / px_scale_y;
                        Self::draw_quad(gl, prog, tex_id, sx, sy, layer_rect.width as f32, layer_rect.height as f32, 0);
                    }
                } else {
                    // Pure zero-upload fast path: draw cached persistent textures at exact saved rects.
                    for (tex_id, layer_rect, _) in self.kit_layer_textures.into_iter().flatten() {
                        let sx = (layer_rect.x as f32 * px_scale_x).round() / px_scale_x;
                        let sy = (layer_rect.y as f32 * px_scale_y).round() / px_scale_y;
                        Self::draw_quad(gl, prog, tex_id, sx, sy, layer_rect.width as f32, layer_rect.height as f32, 0);
                    }
                }
            }

            let gl = &self.gl;
            self.window_textures.retain(|id, wt| {
                if seen_surfaces.contains(id) {
                    true
                } else {
                    if !wt.egl_image.is_null() {
                        if let Some(ref api) = self.dmabuf_api {
                            api.destroy_image(self.display, wt.egl_image);
                        }
                    }
                    (gl.delete_textures)(1, &wt.tex_id);
                    false
                }
            });

            let cpu_us = frame_start.elapsed().as_micros() as u64;
            let swap_start = std::time::Instant::now();
            // Both EGL_ANDROID_presentation_time and EGL_KHR_swap_buffers_with_damage
            // are window-surface operations; on Adreno 830, calling
            // eglSwapBuffersWithDamageKHR on a pbuffer segfaults and
            // eglPresentationTimeANDROID returns EGL_BAD_SURFACE (0x300d).
            if let (Some(pres_fn), Some(ts_ns)) =
                (self.egl.presentation_time, self.pending_presentation_ns.take())
            {
                if self.is_window_surface && self.has_presentation_time {
                    let _ = pres_fn(self.display, self.surface, ts_ns);
                }
            }
            let frame_damage = self.pending_damage.take();
            let swap_ok = if let Some(dmg_fn) = self
                .egl
                .swap_buffers_with_damage
                .filter(|_| self.is_window_surface && self.has_swap_with_damage)
            {
                let mut buffer_age: c_int = 0;
                let age_ok = self.has_buffer_age
                    && (self.egl.query_surface)(
                        self.display,
                        self.surface,
                        EGL_BUFFER_AGE_EXT,
                        &mut buffer_age,
                    ) != 0;
                let dmg_rect = if age_ok && buffer_age > 0 {
                    match frame_damage {
                        Some(d) => damage_to_egl_rect(d, vw, vh),
                        None => [0 as c_int, 0, vw, vh],
                    }
                } else {
                    // Fall back to full-surface damage when force_redraw / full-scene change
                    // occurred, EGL_EXT_buffer_age is absent, or buffer_age == 0.
                    [0 as c_int, 0, vw, vh]
                };
                dmg_fn(self.display, self.surface, dmg_rect.as_ptr(), 1)
            } else {
                (self.egl.swap_buffers)(self.display, self.surface)
            };
            let submit_us = swap_start.elapsed().as_micros() as u64;
            if swap_ok == 0 {
                let err = (self.egl.get_error)();
                if err == EGL_CONTEXT_LOST {
                    self.metrics.context_losses = self.metrics.context_losses.saturating_add(1);
                    self.reset_lost_context();
                    eprintln!(
                        "dl-platform-android: EGL_CONTEXT_LOST (0x300e) #{} — destroyed lost EGLContext and cleared surface state for rebuild",
                        self.metrics.context_losses
                    );
                    return Err(format!(
                        "EGL_CONTEXT_LOST (0x300e) #{}: destroyed lost context and cleared surface state for recovery",
                        self.metrics.context_losses
                    ));
                }
                return Err(format!("eglSwapBuffers failed (err=0x{err:x})"));
            }
            self.metrics
                .record_submitted_frame(cpu_us, submit_us, self.frame_pacer.frame_budget_us());
            if self.is_software {
                self.metrics.fallback_frames = self.metrics.fallback_frames.saturating_add(1);
            }
            self.metrics
                .flow
                .record(BufferFlowStage::HostCompositor, !self.is_software, 0);
        }
        Ok(true)
    }
}

impl Drop for AndroidEglPresenter {
    fn drop(&mut self) {
        self.detach_surface();
        unsafe {
            if self.context != EGL_NO_CONTEXT {
                let _ = (self.egl.destroy_context)(self.display, self.context);
                self.context = EGL_NO_CONTEXT;
            }
            let _ = (self.egl.terminate)(self.display);
        }
    }
}

impl dl_compositor::PresenterBackend for AndroidEglPresenter {
    fn set_theme_mode(&mut self, mode: ThemeMode) {
        Self::set_theme_mode(self, mode);
    }

    unsafe fn attach_native_window(
        &mut self,
        output: &Output,
        native_window: *mut core::ffi::c_void,
    ) -> Result<(), String> {
        Self::attach_native_window(self, output, native_window)
    }

    fn detach_surface(&mut self) {
        Self::detach_surface(self);
    }

    fn has_surface(&self) -> bool {
        Self::has_surface(self)
    }

    fn query_surface_size(&self) -> Option<dl_core::Size> {
        self.query_surface_size().map(|(w, h)| dl_core::Size::new(w, h))
    }

    fn caps(&self) -> dl_graphics::PresenterCaps {
        let zc = self.zero_copy_caps();
        dl_graphics::PresenterCaps {
            dmabuf_import: zc.dmabuf_import,
            dmabuf_modifiers: zc.dmabuf_modifiers,
            external_gpu_buffer_interop: zc.ahb_interop,
            // EGL_ANDROID_native_fence_sync provides explicit native sync_file fences only on
            // the AHardwareBuffer path; Smithay 0.7 Dmabuf imports remain implicit sync.
            explicit_sync: zc.explicit_sync && zc.ahb_interop,
            format_count: self.dmabuf_format_count,
        }
    }

    fn hardware_acceleration(&self) -> bool {
        self.surface != EGL_NO_SURFACE && !self.is_software
    }

    fn blur_supported(&self) -> bool {
        self.surface != EGL_NO_SURFACE && !self.is_software && self.program.is_some()
    }

    fn set_refresh_rate_mhz(&mut self, refresh_mhz: u32) {
        self.frame_pacer.set_refresh_rate_mhz(refresh_mhz);
    }

    fn set_presentation_time_ns(&mut self, presentation_ns: Option<i64>) {
        self.pending_presentation_ns = presentation_ns;
    }

    fn frame_metrics(&self) -> ExtendedRenderMetrics {
        self.metrics
    }

    fn diagnostics(&self) -> GpuDiagnosticsReport {
        let caps = self.caps();
        let hw = self.hardware_acceleration();
        let mut workarounds = Vec::new();
        if !self.has_buffer_age {
            workarounds.push(DriverWorkaround::DisableBufferAge.as_str().to_string());
        }
        if !caps.dmabuf_import {
            workarounds.push(DriverWorkaround::NoEglDmabufImport.as_str().to_string());
            workarounds.push(DriverWorkaround::SafeShmToolkitFallback.as_str().to_string());
        }
        let backend = if self.is_software {
            GpuBackendKind::SoftwareLlvmpipe
        } else if caps.external_gpu_buffer_interop {
            GpuBackendKind::HostDirectGpu
        } else {
            GpuBackendKind::SoftwareCpu
        };
        let base_pres = if self.has_swap_with_damage && self.has_presentation_time {
            "egl-swap-damage+presentation-time"
        } else if self.has_swap_with_damage {
            "egl-swap-damage"
        } else {
            "egl-swap-buffers"
        };
        let sync_mode = if caps.explicit_sync && caps.dmabuf_import {
            "ahb-explicit+dmabuf-implicit"
        } else if caps.explicit_sync {
            "ahb-explicit"
        } else if caps.dmabuf_import {
            "dmabuf-implicit"
        } else {
            "implicit"
        };
        let pres_mode = format!("{base_pres} ({sync_mode})");
        let has_ahb_client = !self.ahb_textures.is_empty();
        let mut r = GpuDiagnosticsReport {
            active_backend: backend.as_str().to_string(),
            gpu_device: if self.gl_renderer.is_empty() {
                "unknown".to_string()
            } else {
                self.gl_renderer.clone()
            },
            driver_name: self.gl_vendor.clone(),
            driver_info: self.gl_version.clone(),
            vulkan_version: "see-gpu-host-probe".to_string(),
            gl_version: self.gl_version.clone(),
            hardware_accelerated: hw,
            blur_supported: self.blur_supported(),
            dmabuf_import: caps.dmabuf_import,
            dmabuf_modifiers: caps.dmabuf_modifiers,
            external_buffer_interop: caps.external_gpu_buffer_interop,
            explicit_sync: caps.explicit_sync,
            swap_with_damage: self.has_swap_with_damage,
            presentation_time: self.has_presentation_time,
            presentation_mode: pres_mode,
            zero_copy_path: caps
                .classify_buffer_path(has_ahb_client, false)
                .as_str()
                .to_string(),
            refresh_mhz: self.frame_pacer.refresh_mhz(),
            format_count: caps.format_count,
            fallback_reason: if self.is_software {
                Some("Android GL_RENDERER reported software rasterizer".to_string())
            } else if !caps.dmabuf_import {
                Some("EGL_EXT_image_dma_buf_import unavailable; wl_shm uses CPU upload, AHB uses zero-copy".to_string())
            } else {
                None
            },
            workarounds,
            ..Default::default()
        };
        r.apply_metrics(&self.metrics);
        r
    }

    fn query_dmabuf_formats(&self) -> Vec<DmabufFormat> {
        Self::query_dmabuf_formats(self)
    }

    fn destroy_buffers(&mut self, destroyed_ids: Vec<ObjectId>) {
        Self::destroy_buffers(self, destroyed_ids);
    }

    fn render_scene(&mut self, state: &DlCompositorState) -> Result<bool, String> {
        Self::render_scene(self, state)
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dl_core::{
        DisplayCapabilities, GraphicsCapabilities, InputCapabilities, Insets,
        IntegrationCapabilities, OutputInfo, PlatformCapabilities, Rotation, Size,
        SystemCapabilities,
    };
    use smithay::reexports::wayland_server::Display;

    #[test]
    fn dmabuf_y_inverted_uv_flip_and_damage_math() {
        // Uninverted UV range stays anchored at v=0 -> v_clip.
        assert_eq!(resolve_v_range(1.0, false), (0.0, 1.0));
        assert_eq!(resolve_v_range(0.6, false), (0.0, 0.6));
        assert_eq!(resolve_v_range(-0.2, false), (0.0, 0.0));
        assert_eq!(resolve_v_range(1.4, false), (0.0, 1.0));

        // Y-inverted UV range flips (0.0, 1.0) -> (1.0, 0.0) and keeps top anchored when clipped.
        assert_eq!(resolve_v_range(1.0, true), (1.0, 0.0));
        let (v0, v1) = resolve_v_range(0.6, true);
        assert!((v0 - 1.0).abs() < 1e-6 && (v1 - 0.4).abs() < 1e-6);
        assert!((v0 + 0.0 * (v1 - v0) - 1.0).abs() < 1e-6);
        assert!((v0 + 1.0 * (v1 - v0) - 0.4).abs() < 1e-6);

        // Damage rect union ignores empty rects and merges disjoint/overlapping bounds.
        assert_eq!(union_damage_rect(None, [10, 20, 0, 5]), None);
        let u1 = union_damage_rect(None, [10, 20, 100, 50]);
        assert_eq!(u1, Some([10, 20, 100, 50]));
        let u2 = union_damage_rect(u1, [50, 10, 120, 80]);
        assert_eq!(u2, Some([10, 10, 160, 80]));
        assert_eq!(union_damage_rect(u2, [0, 0, 0, 0]), u2);

        // Logical rect -> clipped physical px damage with padding.
        assert_eq!(
            logical_rect_to_px_damage(Rect::new(0, 0, 0, 10), 2.0, 2.0, 1080, 2400, 2),
            None
        );
        assert_eq!(
            logical_rect_to_px_damage(Rect::new(10, 20, 100, 50), 1.5, 2.0, 1080, 2400, 2),
            Some([13, 38, 154, 104])
        );
        assert_eq!(
            logical_rect_to_px_damage(Rect::new(-5, -10, 600, 1300), 2.0, 2.0, 1080, 2400, 2),
            Some([0, 0, 1080, 2400])
        );

        // Top-left physical damage -> bottom-left EGL swap damage conversion.
        assert_eq!(damage_to_egl_rect([0, 0, 1080, 96], 1080, 2400), [0, 2304, 1080, 96]);
        assert_eq!(damage_to_egl_rect([200, 2240, 680, 140], 1080, 2400), [200, 20, 680, 140]);
        assert_eq!(damage_to_egl_rect([0, 0, 1080, 2400], 1080, 2400), [0, 0, 1080, 2400]);
        assert_eq!(damage_to_egl_rect([-20, -10, 50, 60], 1080, 2400), [0, 2350, 30, 50]);
        assert_eq!(damage_to_egl_rect([0, 0, 0, 0], 1080, 2400), [0, 0, 1080, 2400]);
    }

    #[test]
    fn android_gles2_presenter_renders_shell_scene_to_pbuffer() {
        static TEST_XKB_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        let xkb_root = TEST_XKB_DIR.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("dl-gles-xkb-shared-{}", std::process::id()));
            dl_compositor::keymap::ensure_xkb_config_root(&dir).expect("ensure xkb").expect("xkb root")
        });
        if std::env::var_os("XKB_CONFIG_ROOT").is_none() {
            std::env::set_var("XKB_CONFIG_ROOT", xkb_root);
        }

        let mut presenter =
            AndroidEglPresenter::new_with_surface_type(EGL_PBUFFER_BIT, ThemeMode::Dark)
                .expect("init Android libEGL.so + libGLESv2.so");
        presenter.attach_pbuffer(360, 640).expect("attach pbuffer");

        let display: Display<DlCompositorState> = Display::new().unwrap();
        let output_info = OutputInfo::from_physical(
            1,
            Size::new(360, 640),
            120,
            60_000,
            Rotation::Normal,
            Insets::zero(),
        );
        let mut caps = PlatformCapabilities {
            graphics: GraphicsCapabilities {
                hardware_acceleration: true,
                dmabuf_import: false,
                explicit_sync: false,
                blur_supported: false,
            },
            display: DisplayCapabilities {
                rotation: true,
                multiple_outputs: false,
                refresh_rate_control: false,
                safe_area_insets: true,
            },
            input: InputCapabilities {
                touch: true,
                pointer: true,
                keyboard: true,
                stylus: false,
            },
            system: SystemCapabilities {
                audio: false,
                networking: false,
                battery: false,
                notifications: false,
            },
            integration: IntegrationCapabilities {
                clipboard: false,
                ime: false,
                file_portal: false,
            },
        };
        caps.graphics.blur_supported = true;
        let mut state = DlCompositorState::new(&display.handle(), output_info, caps, None)
            .expect("create DlCompositorState");
        state.shell.set_apps(vec![
            dl_ipc::AppEntry {
                desktop_id: "org.dl.files.desktop".into(),
                name: "Files".into(),
                comment: "Browse files".into(),
                icon: "system-file-manager".into(),
                categories: vec!["System".into()],
                terminal: false,
            },
            dl_ipc::AppEntry {
                desktop_id: "org.dl.terminal.desktop".into(),
                name: "Terminal".into(),
                comment: "Shell".into(),
                icon: "utilities-terminal".into(),
                categories: vec!["System".into()],
                terminal: false,
            },
        ]);
        state.shell.clock_label = "05:50".into();
        state.shell.date_label = "Sat, Dec 27".into();
        state.wallpaper_dark = Some((16, 16, vec![64u8; 16 * 16 * 4]));
        state.wallpaper_revision = 1;

        let rendered = presenter.render_scene(&state).expect("render shell scene");
        assert!(rendered);
        let zc = presenter.zero_copy_caps();
        let fmts = presenter.query_dmabuf_formats();
        let diag = <AndroidEglPresenter as dl_compositor::PresenterBackend>::diagnostics(&presenter);
        eprintln!(
            "live EGL zero-copy probe: dmabuf_import={} modifiers={} ahb_interop={} explicit_sync={} formats={}",
            zc.dmabuf_import,
            zc.dmabuf_modifiers,
            zc.ahb_interop,
            zc.explicit_sync,
            fmts.len()
        );
        eprintln!(
            "live EGL diagnostics: device='{}' backend='{}' hw={} blur={} swap_dmg={} pres_time={} formats={} path='{}' submitted={} skipped={} workarounds={:?}",
            diag.gpu_device,
            diag.active_backend,
            diag.hardware_accelerated,
            diag.blur_supported,
            diag.swap_with_damage,
            diag.presentation_time,
            diag.format_count,
            diag.zero_copy_path,
            diag.frames_submitted,
            diag.frames_skipped_idle,
            diag.workarounds,
        );
        assert_eq!(diag.format_count, fmts.len());
        assert!(diag.frames_submitted >= 1);
        assert!(!diag.gpu_device.is_empty() && diag.gpu_device != "unknown");
        if !presenter.is_software {
            assert!(diag.hardware_accelerated);
            assert!(diag.blur_supported);
        }
        assert!(
            presenter
                .wallpaper_cache
                .as_ref()
                .and_then(|wc| wc.blur_tex_id)
                .is_some(),
            "expected quarter-res GLES2 Gaussian blur backdrop FBO texture"
        );
        let idle = presenter.render_scene(&state).expect("idle redraw skipped");
        assert!(!idle, "idle VSync must skip redundant GL/EGL redraws");
        let diag_after = <AndroidEglPresenter as dl_compositor::PresenterBackend>::diagnostics(&presenter);
        assert!(diag_after.frames_skipped_idle >= 1, "expected idle skip metric increment");

        let mut pixels = vec![0u8; 360 * 640 * 4];
        unsafe {
            (presenter.gl.read_pixels)(
                0,
                0,
                360,
                640,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                pixels.as_mut_ptr() as *mut c_void,
            );
        }
        let non_zero = pixels.chunks_exact(4).filter(|p| p[0] | p[1] | p[2] != 0).count();
        assert!(non_zero > 1000, "expected rendered shell pixels, got {non_zero}");
    }

    #[test]
    fn ahb_zero_copy_round_trip_with_native_fences_on_device() {
        use std::io::{Read, Write};
        use std::os::unix::io::AsRawFd;
        use std::os::unix::net::UnixStream;
        use crate::dmabuf_android::{
            send_fd_with_tag, wait_fence_fd, AhbFrameHeader, AhbProducer,
            AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM, AHARDWAREBUFFER_USAGE_CPU_WRITE_OFTEN,
            AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE, AHB_HEADER_BYTES,
        };

        static TEST_XKB_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        let xkb_root = TEST_XKB_DIR.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("dl-gles-xkb-shared-{}", std::process::id()));
            dl_compositor::keymap::ensure_xkb_config_root(&dir).expect("ensure xkb").expect("xkb root")
        });
        if std::env::var_os("XKB_CONFIG_ROOT").is_none() {
            std::env::set_var("XKB_CONFIG_ROOT", xkb_root);
        }

        let mut presenter =
            AndroidEglPresenter::new_with_surface_type(EGL_PBUFFER_BIT, ThemeMode::Dark)
                .expect("init Android libEGL.so + libGLESv2.so");
        presenter.attach_pbuffer(360, 640).expect("attach pbuffer");
        let caps = presenter.zero_copy_caps();
        if !caps.ahb_interop {
            eprintln!("skipping AHB E2E: ahb_interop=false on this device");
            return;
        }

        let display: Display<DlCompositorState> = Display::new().unwrap();
        let output_info = OutputInfo::from_physical(
            1,
            Size::new(360, 640),
            120,
            60_000,
            Rotation::Normal,
            Insets::zero(),
        );
        let dl_caps = PlatformCapabilities {
            graphics: GraphicsCapabilities {
                hardware_acceleration: true,
                dmabuf_import: false,
                explicit_sync: caps.explicit_sync,
                blur_supported: true,
            },
            display: DisplayCapabilities {
                rotation: true,
                multiple_outputs: false,
                refresh_rate_control: false,
                safe_area_insets: true,
            },
            input: InputCapabilities { touch: true, pointer: true, keyboard: true, stylus: false },
            system: SystemCapabilities {
                audio: false,
                networking: false,
                battery: false,
                notifications: false,
            },
            integration: IntegrationCapabilities {
                clipboard: false,
                ime: false,
                file_portal: false,
            },
        };
        let mut state = DlCompositorState::new(&display.handle(), output_info, dl_caps, None)
            .expect("create DlCompositorState");
        let w1 = state.wm.create_window(
            dl_core::WindowRole::Toplevel,
            "org.dl.ahb.test",
            "AHB Zero-Copy",
            Rect::new(20, 60, 220, 220),
        );
        state.wm.map_window(w1).expect("map window");
        state.wm.focus_window(w1).expect("focus window");

        let slot_rect = state
            .build_shell_scene()
            .into_iter()
            .find_map(|c| match c {
                SceneCommand::WindowSurfaceSlot { window_id, dest, .. } if window_id == w1 => Some(dest),
                _ => None,
            })
            .expect("WindowSurfaceSlot emitted for mapped window");

        let (mut prod_sock, mut cons_sock) = UnixStream::pair().expect("UnixStream::pair");
        let timeout = Some(std::time::Duration::from_secs(3));
        prod_sock.set_read_timeout(timeout).unwrap();
        prod_sock.set_write_timeout(timeout).unwrap();
        cons_sock.set_read_timeout(timeout).unwrap();
        cons_sock.set_write_timeout(timeout).unwrap();

        let (expected_r, expected_g, expected_b) = (0x22u8, 0xCCu8, 0xFFu8);
        let prod_thread = std::thread::spawn(move || {
            let prod = AhbProducer::allocate(
                128,
                128,
                AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM,
                AHARDWAREBUFFER_USAGE_CPU_WRITE_OFTEN | AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE,
            )
            .expect("AhbProducer::allocate");
            let mut rgba = Vec::with_capacity(128 * 128 * 4);
            for _ in 0..(128 * 128) {
                rgba.extend_from_slice(&[expected_r, expected_g, expected_b, 0xFF]);
            }
            let acq_fence = prod.write_rgba_and_unlock(&rgba).expect("write_rgba_and_unlock");
            let had_acq = acq_fence.is_some();
            let rel_fence = prod
                .send_frame(&mut prod_sock, w1.0, acq_fence)
                .expect("AhbProducer::send_frame");
            let rel_info = rel_fence.map(|fd| wait_fence_fd(fd.as_raw_fd(), 2000));
            (prod.desc.stride, had_acq, rel_info)
        });

        let mut hdr_buf = [0u8; AHB_HEADER_BYTES];
        cons_sock.read_exact(&mut hdr_buf).expect("read DLAH header");
        let hdr = AhbFrameHeader::decode(&hdr_buf).expect("decode DLAH header");
        assert_eq!(hdr.window_id, w1.0);
        let acq_waited = presenter
            .import_ahb_frame_from_socket(
                WindowId(hdr.window_id),
                cons_sock.as_raw_fd(),
                hdr.has_acquire_fence,
            )
            .expect("import_ahb_frame_from_socket");
        let rendered = presenter.render_scene(&state).expect("render AHB scene");
        assert!(rendered, "AHB import must trigger compositor redraw");
        let diag = <AndroidEglPresenter as dl_compositor::PresenterBackend>::diagnostics(&presenter);
        assert!(diag.zero_copy_imports >= 1, "expected zero_copy_imports >= 1 in diagnostics");
        assert_eq!(diag.zero_copy_path, "gpu-import-no-cpu-copy");
        let rel_fence = presenter.export_release_fence();
        if caps.explicit_sync {
            assert!(rel_fence.is_some(), "expected EGL_ANDROID_native_fence_sync release fence FD");
        }
        let reply = [1u8, rel_fence.is_some() as u8, 0u8, 0u8];
        cons_sock.write_all(&reply).expect("write AHB reply");
        if let Some(ref rf) = rel_fence {
            send_fd_with_tag(cons_sock.as_raw_fd(), 1, rf.as_raw_fd()).expect("send release fence");
        }

        let (stride, had_acq, rel_info) = prod_thread.join().expect("producer thread join");

        let sample_x = (slot_rect.x + slot_rect.width as i32 / 2).clamp(0, 359);
        let sample_y_top = (slot_rect.y + slot_rect.height as i32 / 2).clamp(0, 639);
        let gl_y = 639 - sample_y_top;
        let mut px = [0u8; 4];
        unsafe {
            (presenter.gl.read_pixels)(
                sample_x,
                gl_y,
                1,
                1,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                px.as_mut_ptr() as *mut c_void,
            );
        }
        eprintln!(
            "live AHB E2E: stride={} acquire_fd={} acquire_waited={} release_fence={:?} slot=({},{},{}x{}) sample=({},{}) rgba=({},{},{},{})",
            stride,
            had_acq,
            acq_waited,
            rel_info,
            slot_rect.x,
            slot_rect.y,
            slot_rect.width,
            slot_rect.height,
            sample_x,
            sample_y_top,
            px[0],
            px[1],
            px[2],
            px[3]
        );
        if let Some(signaled) = rel_info {
            assert!(signaled, "native release fence FD did not signal within 2000ms");
        }
        assert!(
            (px[0] as i32 - expected_r as i32).abs() <= 4
                && (px[1] as i32 - expected_g as i32).abs() <= 4
                && (px[2] as i32 - expected_b as i32).abs() <= 4,
            "expected zero-copy AHB RGB near ({expected_r},{expected_g},{expected_b}), got ({},{},{})",
            px[0],
            px[1],
            px[2]
        );
    }
}
