//! DroidLinux `gpu-host` (`libgpuhost.so`):
//! - Probes `/dev/kgsl-3d0` (O_RDWR, direct Turnip+Zink Path A), `/dev/dma_heap/system`
//!   (O_RDONLY), `/dev/mali0` (O_RDWR), host `libvulkan.so` (Properties2, DriverProperties,
//!   Vulkan 1.2/1.3 features, queue families, memory heaps, key extensions, and live
//!   external buffer/semaphore/fence handle properties), and host `libEGL.so` + `libGLESv2.so`.
//! - Selects the strongest backend strictly from live capabilities (not GPU brand alone).
//! - Records honest Venus feasibility status (`venus_supported=false` when host Vulkan lacks
//!   `VK_EXT_external_memory_dma_buf` + `VK_EXT_image_drm_format_modifier` +
//!   `VK_EXT_queue_family_foreign` + `VK_KHR_external_memory_fd`).
//! - Serves `files/run/gpu-host.sock` (`0700`, `SO_PEERCRED` verified) speaking `DLGP`.
//!   Command proxying for non-KGSL GPUs remains honestly marked `proxy_status="stub"` until
//!   a standalone host transport passes feasibility on target hardware.

mod transport;

use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

const MAX_GPU_CLIENTS: usize = 16;
static ACTIVE_CLIENTS: AtomicUsize = AtomicUsize::new(0);

const RTLD_LAZY: c_int = 1;
const SOL_SOCKET: c_int = 1;
const SO_PEERCRED: c_int = 17;
const MAGIC: [u8; 4] = *b"DLGP";
const CMD_GET_CAPS: u32 = 1;
const CMD_PING: u32 = 2;

const EGL_DEFAULT_DISPLAY: *mut c_void = core::ptr::null_mut();
const EGL_NO_DISPLAY: *mut c_void = core::ptr::null_mut();
const EGL_NO_CONTEXT: *mut c_void = core::ptr::null_mut();
const EGL_NO_SURFACE: *mut c_void = core::ptr::null_mut();
const EGL_EXTENSIONS: c_int = 0x3055;
const EGL_SURFACE_TYPE: c_int = 0x3033;
const EGL_PBUFFER_BIT: c_int = 0x0001;
const EGL_RENDERABLE_TYPE: c_int = 0x3040;
const EGL_OPENGL_ES2_BIT: c_int = 0x0004;
const EGL_RED_SIZE: c_int = 0x3024;
const EGL_GREEN_SIZE: c_int = 0x3023;
const EGL_BLUE_SIZE: c_int = 0x3022;
const EGL_ALPHA_SIZE: c_int = 0x3021;
const EGL_WIDTH: c_int = 0x3057;
const EGL_HEIGHT: c_int = 0x3056;
const EGL_CONTEXT_CLIENT_VERSION: c_int = 0x3098;
const EGL_NONE: c_int = 0x3038;
const GL_VENDOR: c_uint = 0x1F00;
const GL_RENDERER: c_uint = 0x1F01;
const GL_VERSION: c_uint = 0x1F02;
const GL_EXTENSIONS: c_uint = 0x1F03;

// Vulkan structure types (Khronos Vulkan 1.3 spec)
const VK_STRUCTURE_TYPE_APPLICATION_INFO: u32 = 0;
const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: u32 = 1;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2: u32 = 1000059000;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2: u32 = 1000059001;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES: u32 = 51;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES: u32 = 53;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRIVER_PROPERTIES: u32 = 1000196000;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_BUFFER_INFO: u32 = 1000071002;
const VK_STRUCTURE_TYPE_EXTERNAL_BUFFER_PROPERTIES: u32 = 1000071003;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_SEMAPHORE_INFO: u32 = 1000076000;
const VK_STRUCTURE_TYPE_EXTERNAL_SEMAPHORE_PROPERTIES: u32 = 1000076001;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_FENCE_INFO: u32 = 1000112000;
const VK_STRUCTURE_TYPE_EXTERNAL_FENCE_PROPERTIES: u32 = 1000112001;

const VK_EXT_MEM_HANDLE_OPAQUE_FD: u32 = 0x0001;
const VK_EXT_MEM_HANDLE_DMA_BUF_EXT: u32 = 0x0200;
const VK_EXT_MEM_HANDLE_AHB_ANDROID: u32 = 0x0400;
const VK_EXT_SEM_HANDLE_OPAQUE_FD: u32 = 0x0001;
const VK_EXT_SEM_HANDLE_SYNC_FD: u32 = 0x0010;
const VK_EXT_FENCE_HANDLE_OPAQUE_FD: u32 = 0x0001;
const VK_EXT_FENCE_HANDLE_SYNC_FD: u32 = 0x0008;
const VK_EXT_FEATURE_EXPORTABLE: u32 = 0x0002;
const VK_EXT_FEATURE_IMPORTABLE: u32 = 0x0004;
const VK_EXT_SYNC_EXPORTABLE: u32 = 0x0001;
const VK_EXT_SYNC_IMPORTABLE: u32 = 0x0002;
const VK_HEAP_DEVICE_LOCAL_BIT: u32 = 0x0001;

#[repr(C)]
struct UCred {
    pid: i32,
    uid: u32,
    gid: u32,
}

#[repr(C)]
struct VkApplicationInfo {
    s_type: u32,
    p_next: *const c_void,
    p_app_name: *const c_char,
    app_ver: u32,
    p_engine_name: *const c_char,
    engine_ver: u32,
    api_version: u32,
}

#[repr(C)]
struct VkInstanceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    p_app_info: *const VkApplicationInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_ext_count: u32,
    pp_enabled_ext_names: *const *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkExtensionProperties {
    extension_name: [u8; 256],
    spec_version: u32,
}

#[repr(C)]
struct VkPhysicalDeviceProperties {
    api_version: u32,
    driver_version: u32,
    vendor_id: u32,
    device_id: u32,
    device_type: u32,
    device_name: [u8; 256],
    pipeline_cache_uuid: [u8; 16],
    _pad_limits: u32,
    limits_raw: [u8; 504],
    sparse_raw: [u8; 20],
    _pad: [u8; 4],
}

#[repr(C)]
struct VkPhysicalDeviceProperties2 {
    s_type: u32,
    p_next: *mut c_void,
    properties: VkPhysicalDeviceProperties,
}

#[repr(C)]
struct VkPhysicalDeviceDriverProperties {
    s_type: u32,
    p_next: *mut c_void,
    driver_id: u32,
    driver_name: [u8; 256],
    driver_info: [u8; 256],
    conformance_version: [u8; 4],
}

#[repr(C)]
struct VkPhysicalDeviceMemoryHeap {
    size: u64,
    flags: u32,
    _pad: u32,
}

#[repr(C)]
struct VkPhysicalDeviceMemoryType {
    property_flags: u32,
    heap_index: u32,
}

#[repr(C)]
struct VkPhysicalDeviceMemoryProperties {
    memory_type_count: u32,
    memory_types: [VkPhysicalDeviceMemoryType; 32],
    memory_heap_count: u32,
    memory_heaps: [VkPhysicalDeviceMemoryHeap; 16],
}

#[repr(C)]
struct VkQueueFamilyProperties {
    queue_flags: u32,
    queue_count: u32,
    timestamp_valid_bits: u32,
    min_image_transfer_granularity: [u32; 3],
}

#[repr(C)]
struct VkPhysicalDeviceExternalBufferInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    usage: u32,
    handle_type: u32,
}

#[repr(C)]
struct VkExternalMemoryProperties {
    external_memory_features: u32,
    export_from_imported_handle_types: u32,
    compatible_handle_types: u32,
}

#[repr(C)]
struct VkExternalBufferProperties {
    s_type: u32,
    p_next: *mut c_void,
    external_memory_properties: VkExternalMemoryProperties,
}

#[repr(C)]
struct VkPhysicalDeviceExternalSemaphoreInfo {
    s_type: u32,
    p_next: *const c_void,
    handle_type: u32,
}

#[repr(C)]
struct VkExternalSemaphoreProperties {
    s_type: u32,
    p_next: *mut c_void,
    export_from_imported_handle_types: u32,
    compatible_handle_types: u32,
    external_semaphore_features: u32,
}

#[repr(C)]
struct VkPhysicalDeviceExternalFenceInfo {
    s_type: u32,
    p_next: *const c_void,
    handle_type: u32,
}

#[repr(C)]
struct VkExternalFenceProperties {
    s_type: u32,
    p_next: *mut c_void,
    export_from_imported_handle_types: u32,
    compatible_handle_types: u32,
    external_fence_features: u32,
}

// Generic byte-backed structs for VkPhysicalDeviceVulkan12Features / 13Features so
// field offsets match the exact C ABI (sType: u32, pad: u32, pNext: ptr, VkBool32[]...).
#[repr(C)]
struct VkFeatures2Raw {
    s_type: u32,
    p_next: *mut c_void,
    features: [u32; 55],
}

#[repr(C)]
struct VkVulkan12FeaturesRaw {
    s_type: u32,
    p_next: *mut c_void,
    bools: [u32; 47],
}

#[repr(C)]
struct VkVulkan13FeaturesRaw {
    s_type: u32,
    p_next: *mut c_void,
    bools: [u32; 15],
}

extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn getsockopt(fd: i32, level: i32, optname: i32, optval: *mut u8, optlen: *mut u32) -> i32;
    fn geteuid() -> u32;
}

#[derive(Clone, Debug, Default)]
struct VulkanProbe {
    device_name: String,
    vendor_id: u32,
    device_id: u32,
    driver_version: u32,
    driver_id: u32,
    driver_name: String,
    driver_info: String,
    device_type: u32,
    api_major: u32,
    api_minor: u32,
    api_patch: u32,
    max_image_dim_2d: u32,
    queue_family_count: u32,
    device_local_heap_mib: u64,
    ext_count: usize,
    ext_memory_fd: bool,
    ext_memory_dma_buf: bool,
    ext_image_drm_format_modifier: bool,
    ext_queue_family_foreign: bool,
    ext_memory_ahb: bool,
    ext_semaphore_fd: bool,
    ext_fence_fd: bool,
    ext_graphics_pipeline_library: bool,
    timeline_semaphore: bool,
    synchronization2: bool,
    dynamic_rendering: bool,
    buffer_device_address: bool,
    descriptor_indexing: bool,
    dma_buf_features: u32,
    opaque_fd_features: u32,
    ahb_features: u32,
    sem_opaque_fd_features: u32,
    sem_sync_fd_features: u32,
    fence_opaque_fd_features: u32,
    fence_sync_fd_features: u32,
}

#[derive(Clone, Debug, Default)]
struct EglProbe {
    egl_version: String,
    gl_vendor: String,
    gl_renderer: String,
    gl_version: String,
    dmabuf_import: bool,
    dmabuf_modifiers: bool,
    ahb_interop: bool,
    native_fence_sync: bool,
    swap_with_damage: bool,
    buffer_age: bool,
    presentation_time: bool,
}

#[derive(Clone, Debug)]
struct GpuCaps {
    path: &'static str,
    backend: &'static str,
    proxy_status: &'static str,
    hardware_accelerated: bool,
    kgsl_rw: bool,
    dma_heap_r: bool,
    mali_rw: bool,
    dri_render_rw: bool,
    venus_supported: bool,
    fallback_reason: Option<String>,
    workarounds: Vec<&'static str>,
    vk: VulkanProbe,
    egl: EglProbe,
}

fn has_vk_ext(exts: &[VkExtensionProperties], target: &str) -> bool {
    exts.iter().any(|e| {
        let len = e
            .extension_name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(e.extension_name.len());
        core::str::from_utf8(&e.extension_name[..len]) == Ok(target)
    })
}

fn has_str_tok(exts: &str, needle: &str) -> bool {
    exts.split_whitespace().any(|tok| tok == needle)
}

fn is_software_device(vk: &VulkanProbe, egl: &EglProbe) -> bool {
    if vk.device_type == 4 {
        return true;
    }
    let check = |s: &str| {
        let l = s.to_ascii_lowercase();
        l.contains("llvmpipe")
            || l.contains("softpipe")
            || l.contains("swiftshader")
            || l.contains("lavapipe")
            || l.contains("swrast")
    };
    check(&vk.device_name) || check(&egl.gl_renderer)
}

fn venus_host_supported(vk: &VulkanProbe) -> bool {
    vk.api_major >= 1
        && vk.api_minor >= 2
        && vk.ext_memory_fd
        && vk.ext_memory_dma_buf
        && vk.ext_image_drm_format_modifier
        && vk.ext_queue_family_foreign
        && (vk.dma_buf_features & (VK_EXT_FEATURE_EXPORTABLE | VK_EXT_FEATURE_IMPORTABLE)) != 0
}

fn select_backend(
    kgsl_rw: bool,
    mali_rw: bool,
    vk: &VulkanProbe,
    egl: &EglProbe,
) -> (&'static str, &'static str, bool, bool, Option<String>, Vec<&'static str>) {
    let venus_ok = venus_host_supported(vk);
    let sw = is_software_device(vk, egl);
    let mut workarounds = Vec::new();
    if !egl.buffer_age && !egl.egl_version.is_empty() {
        workarounds.push("disable-buffer-age");
    }
    if !egl.dmabuf_import && !egl.egl_version.is_empty() {
        workarounds.push("no-egl-dmabuf-import");
        workarounds.push("safe-shm-toolkit-fallback");
    }
    if (vk.sem_sync_fd_features != 0 || vk.fence_sync_fd_features != 0)
        && vk.sem_opaque_fd_features == 0
        && vk.fence_opaque_fd_features == 0
    {
        workarounds.push("sync-fd-only-external-sync");
    }
    if vk.api_major >= 1 && !venus_ok {
        workarounds.push("reject-venus-missing-dmabuf");
    }
    if vk.api_major >= 1 && !vk.ext_graphics_pipeline_library {
        workarounds.push("no-graphics-pipeline-library");
    }

    if kgsl_rw && !sw {
        return ("A", "turnip-zink-kgsl", true, venus_ok, None, workarounds);
    }
    if !sw && egl.ahb_interop && egl.native_fence_sync {
        let reason = format!(
            "No direct /dev/kgsl-3d0 access; host EGL AHB+SYNC_FD active (venus_supported={venus_ok}{})",
            if mali_rw { ", mali=rw" } else { "" }
        );
        return ("B", "host-direct-gpu", true, venus_ok, Some(reason), workarounds);
    }
    let reason = if !venus_ok {
        format!(
            "Venus rejected (dma_buf={}, modifier={}, foreign_queue={}, mem_fd={}); software fallback",
            vk.ext_memory_dma_buf,
            vk.ext_image_drm_format_modifier,
            vk.ext_queue_family_foreign,
            vk.ext_memory_fd
        )
    } else if mali_rw {
        "Mali node accessible; standalone Venus proxy integration pending".to_string()
    } else {
        "No supported hardware GPU acceleration path detected".to_string()
    };
    ("B", "llvmpipe-software", false, venus_ok, Some(reason), workarounds)
}

fn cstr_buf_to_string(buf: &[u8]) -> String {
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn format_caps_json(caps: &GpuCaps) -> String {
    let vk = &caps.vk;
    let egl = &caps.egl;
    let dev = if vk.device_name.is_empty() {
        "unavailable"
    } else {
        vk.device_name.as_str()
    };
    let vk_ver = if vk.api_major == 0 {
        "unavailable".to_string()
    } else {
        format!("{}.{}.{}", vk.api_major, vk.api_minor, vk.api_patch)
    };
    let fb = match &caps.fallback_reason {
        Some(s) => format!("\"{}\"", json_escape(s)),
        None => "null".to_string(),
    };
    let wa = caps
        .workarounds
        .iter()
        .map(|w| format!("\"{w}\""))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        concat!(
            "{{\"path\":\"{}\",\"backend\":\"{}\",\"active_backend\":\"{}\",",
            "\"proxy_status\":\"{}\",\"hardware_accelerated\":{},",
            "\"kgsl_rw\":{},\"dma_heap_r\":{},\"mali_rw\":{},\"dri_render_rw\":{},",
            "\"venus_supported\":{},\"device\":\"{}\",\"gpu_device\":\"{}\",",
            "\"vendor\":\"0x{:04x}\",\"device_id\":\"0x{:04x}\",",
            "\"driver_id\":{},\"driver_name\":\"{}\",\"driver_info\":\"{}\",",
            "\"driver_version\":\"0x{:08x}\",\"vulkan\":\"{}\",\"vulkan_version\":\"{}\",",
            "\"gl_version\":\"{}\",\"gl_renderer\":\"{}\",\"egl_version\":\"{}\",",
            "\"max_image_dim_2d\":{},\"queue_families\":{},\"device_local_heap_mib\":{},",
            "\"vk_ext_count\":{},\"ext_memory_fd\":{},\"ext_memory_dma_buf\":{},",
            "\"ext_image_drm_format_modifier\":{},\"ext_queue_family_foreign\":{},",
            "\"ext_memory_ahb\":{},\"ext_semaphore_fd\":{},\"ext_fence_fd\":{},",
            "\"ext_graphics_pipeline_library\":{},\"timeline_semaphore\":{},",
            "\"synchronization2\":{},\"dynamic_rendering\":{},",
            "\"buffer_device_address\":{},\"descriptor_indexing\":{},",
            "\"dma_buf_features\":\"0x{:x}\",\"opaque_fd_features\":\"0x{:x}\",",
            "\"ahb_features\":\"0x{:x}\",\"sem_opaque_fd_features\":\"0x{:x}\",",
            "\"sem_sync_fd_features\":\"0x{:x}\",\"fence_opaque_fd_features\":\"0x{:x}\",",
            "\"fence_sync_fd_features\":\"0x{:x}\",",
            "\"dmabuf_import\":{},\"dmabuf_modifiers\":{},\"external_buffer_interop\":{},",
            "\"explicit_sync\":{},\"swap_with_damage\":{},\"buffer_age\":{},",
            "\"presentation_time\":{},\"fallback_reason\":{},\"workarounds\":[{}]}}"
        ),
        caps.path,
        caps.backend,
        caps.backend,
        caps.proxy_status,
        caps.hardware_accelerated,
        caps.kgsl_rw,
        caps.dma_heap_r,
        caps.mali_rw,
        caps.dri_render_rw,
        caps.venus_supported,
        json_escape(dev),
        json_escape(dev),
        vk.vendor_id,
        vk.device_id,
        vk.driver_id,
        json_escape(&vk.driver_name),
        json_escape(&vk.driver_info),
        vk.driver_version,
        vk_ver,
        vk_ver,
        json_escape(&egl.gl_version),
        json_escape(&egl.gl_renderer),
        json_escape(&egl.egl_version),
        vk.max_image_dim_2d,
        vk.queue_family_count,
        vk.device_local_heap_mib,
        vk.ext_count,
        vk.ext_memory_fd,
        vk.ext_memory_dma_buf,
        vk.ext_image_drm_format_modifier,
        vk.ext_queue_family_foreign,
        vk.ext_memory_ahb,
        vk.ext_semaphore_fd,
        vk.ext_fence_fd,
        vk.ext_graphics_pipeline_library,
        vk.timeline_semaphore,
        vk.synchronization2,
        vk.dynamic_rendering,
        vk.buffer_device_address,
        vk.descriptor_indexing,
        vk.dma_buf_features,
        vk.opaque_fd_features,
        vk.ahb_features,
        vk.sem_opaque_fd_features,
        vk.sem_sync_fd_features,
        vk.fence_opaque_fd_features,
        vk.fence_sync_fd_features,
        egl.dmabuf_import,
        egl.dmabuf_modifiers,
        egl.ahb_interop,
        egl.native_fence_sync,
        egl.swap_with_damage,
        egl.buffer_age,
        egl.presentation_time,
        fb,
        wa,
    )
}

fn can_open_rw(path: &str) -> bool {
    OpenOptions::new().read(true).write(true).open(path).is_ok()
}

fn can_open_r(path: &str) -> bool {
    OpenOptions::new().read(true).open(path).is_ok()
}

fn probe_vulkan() -> VulkanProbe {
    let mut out = VulkanProbe::default();
    unsafe {
        let lib = dlopen(b"libvulkan.so\0".as_ptr() as *const c_char, RTLD_LAZY);
        if lib.is_null() {
            return out;
        }
        macro_rules! sym_opt {
            ($name:expr) => {{
                let p = dlsym(lib, $name.as_ptr() as *const c_char);
                (!p.is_null()).then(|| core::mem::transmute_copy(&p))
            }};
        }
        let Some(vk_create): Option<
            extern "C" fn(*const VkInstanceCreateInfo, *const c_void, *mut *mut c_void) -> i32,
        > = sym_opt!(b"vkCreateInstance\0")
        else {
            return out;
        };
        let Some(vk_enum): Option<extern "C" fn(*mut c_void, *mut u32, *mut *mut c_void) -> i32> =
            sym_opt!(b"vkEnumeratePhysicalDevices\0")
        else {
            return out;
        };
        let Some(vk_destroy): Option<extern "C" fn(*mut c_void, *const c_void)> =
            sym_opt!(b"vkDestroyInstance\0")
        else {
            return out;
        };
        let vk_enum_iext: Option<
            extern "C" fn(*const c_char, *mut u32, *mut VkExtensionProperties) -> i32,
        > = sym_opt!(b"vkEnumerateInstanceExtensionProperties\0");
        let vk_props: Option<extern "C" fn(*mut c_void, *mut VkPhysicalDeviceProperties)> =
            sym_opt!(b"vkGetPhysicalDeviceProperties\0");
        let vk_props2: Option<extern "C" fn(*mut c_void, *mut VkPhysicalDeviceProperties2)> =
            sym_opt!(b"vkGetPhysicalDeviceProperties2\0");
        let vk_feats2: Option<extern "C" fn(*mut c_void, *mut VkFeatures2Raw)> =
            sym_opt!(b"vkGetPhysicalDeviceFeatures2\0");
        let vk_enum_dext: Option<
            extern "C" fn(*mut c_void, *const c_char, *mut u32, *mut VkExtensionProperties) -> i32,
        > = sym_opt!(b"vkEnumerateDeviceExtensionProperties\0");
        let vk_mem_props: Option<
            extern "C" fn(*mut c_void, *mut VkPhysicalDeviceMemoryProperties),
        > = sym_opt!(b"vkGetPhysicalDeviceMemoryProperties\0");
        let vk_q_props: Option<
            extern "C" fn(*mut c_void, *mut u32, *mut VkQueueFamilyProperties),
        > = sym_opt!(b"vkGetPhysicalDeviceQueueFamilyProperties\0");
        let vk_ext_buf: Option<
            extern "C" fn(
                *mut c_void,
                *const VkPhysicalDeviceExternalBufferInfo,
                *mut VkExternalBufferProperties,
            ),
        > = sym_opt!(b"vkGetPhysicalDeviceExternalBufferProperties\0");
        let vk_ext_sem: Option<
            extern "C" fn(
                *mut c_void,
                *const VkPhysicalDeviceExternalSemaphoreInfo,
                *mut VkExternalSemaphoreProperties,
            ),
        > = sym_opt!(b"vkGetPhysicalDeviceExternalSemaphoreProperties\0");
        let vk_ext_fen: Option<
            extern "C" fn(
                *mut c_void,
                *const VkPhysicalDeviceExternalFenceInfo,
                *mut VkExternalFenceProperties,
            ),
        > = sym_opt!(b"vkGetPhysicalDeviceExternalFenceProperties\0");

        let mut req_iexts: Vec<*const c_char> = Vec::new();
        if let Some(ei) = vk_enum_iext {
            let mut cnt: u32 = 0;
            if ei(core::ptr::null(), &mut cnt, core::ptr::null_mut()) == 0 && cnt > 0 {
                let mut exts = vec![core::mem::zeroed::<VkExtensionProperties>(); cnt as usize];
                if ei(core::ptr::null(), &mut cnt, exts.as_mut_ptr()) == 0 {
                    for candidate in [
                        b"VK_KHR_get_physical_device_properties2\0".as_slice(),
                        b"VK_KHR_external_memory_capabilities\0".as_slice(),
                        b"VK_KHR_external_semaphore_capabilities\0".as_slice(),
                        b"VK_KHR_external_fence_capabilities\0".as_slice(),
                    ] {
                        let name = core::str::from_utf8(&candidate[..candidate.len() - 1]).unwrap();
                        if has_vk_ext(&exts, name) {
                            req_iexts.push(candidate.as_ptr() as *const c_char);
                        }
                    }
                }
            }
        }

        let app = VkApplicationInfo {
            s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
            p_next: core::ptr::null(),
            p_app_name: b"DroidLinux\0".as_ptr() as *const c_char,
            app_ver: 1,
            p_engine_name: b"gpu-host\0".as_ptr() as *const c_char,
            engine_ver: 1,
            api_version: (1 << 22) | (3 << 12),
        };
        let ci = VkInstanceCreateInfo {
            s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
            p_next: core::ptr::null(),
            flags: 0,
            p_app_info: &app,
            enabled_layer_count: 0,
            pp_enabled_layer_names: core::ptr::null(),
            enabled_ext_count: req_iexts.len() as u32,
            pp_enabled_ext_names: if req_iexts.is_empty() {
                core::ptr::null()
            } else {
                req_iexts.as_ptr()
            },
        };
        let mut instance: *mut c_void = core::ptr::null_mut();
        if vk_create(&ci, core::ptr::null(), &mut instance) != 0 || instance.is_null() {
            return out;
        }

        let mut count: u32 = 0;
        let _ = vk_enum(instance, &mut count, core::ptr::null_mut());
        if count > 0 {
            let mut devs = vec![core::ptr::null_mut(); count as usize];
            if vk_enum(instance, &mut count, devs.as_mut_ptr()) == 0 && !devs[0].is_null() {
                let pd = devs[0];
                if let Some(p2_fn) = vk_props2 {
                    let mut drv = VkPhysicalDeviceDriverProperties {
                        s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRIVER_PROPERTIES,
                        p_next: core::ptr::null_mut(),
                        driver_id: 0,
                        driver_name: [0; 256],
                        driver_info: [0; 256],
                        conformance_version: [0; 4],
                    };
                    let mut p2 = VkPhysicalDeviceProperties2 {
                        s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
                        p_next: &mut drv as *mut _ as *mut c_void,
                        properties: core::mem::zeroed(),
                    };
                    p2_fn(pd, &mut p2);
                    let pr = &p2.properties;
                    out.device_name = cstr_buf_to_string(&pr.device_name);
                    out.vendor_id = pr.vendor_id;
                    out.device_id = pr.device_id;
                    out.device_type = pr.device_type;
                    out.driver_version = pr.driver_version;
                    out.api_major = (pr.api_version >> 22) & 0x7f;
                    out.api_minor = (pr.api_version >> 12) & 0x3ff;
                    out.api_patch = pr.api_version & 0xfff;
                    out.max_image_dim_2d = u32::from_ne_bytes(pr.limits_raw[0..4].try_into().unwrap());
                    out.driver_id = drv.driver_id;
                    out.driver_name = cstr_buf_to_string(&drv.driver_name);
                    out.driver_info = cstr_buf_to_string(&drv.driver_info);
                } else if let Some(p_fn) = vk_props {
                    let mut pr: VkPhysicalDeviceProperties = core::mem::zeroed();
                    p_fn(pd, &mut pr);
                    out.device_name = cstr_buf_to_string(&pr.device_name);
                    out.vendor_id = pr.vendor_id;
                    out.device_id = pr.device_id;
                    out.device_type = pr.device_type;
                    out.driver_version = pr.driver_version;
                    out.api_major = (pr.api_version >> 22) & 0x7f;
                    out.api_minor = (pr.api_version >> 12) & 0x3ff;
                    out.api_patch = pr.api_version & 0xfff;
                    out.max_image_dim_2d = u32::from_ne_bytes(pr.limits_raw[0..4].try_into().unwrap());
                }

                if let Some(f2_fn) = vk_feats2 {
                    let mut f12 = VkVulkan12FeaturesRaw {
                        s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES,
                        p_next: core::ptr::null_mut(),
                        bools: [0; 47],
                    };
                    let mut f13 = VkVulkan13FeaturesRaw {
                        s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES,
                        p_next: &mut f12 as *mut _ as *mut c_void,
                        bools: [0; 15],
                    };
                    let mut f2 = VkFeatures2Raw {
                        s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
                        p_next: &mut f13 as *mut _ as *mut c_void,
                        features: [0; 55],
                    };
                    f2_fn(pd, &mut f2);
                    // Exact Vulkan 1.2/1.3 bool indices from Khronos vulkan_core.h.
                    out.descriptor_indexing = f12.bools[10] != 0;
                    out.timeline_semaphore = f12.bools[32] != 0;
                    out.buffer_device_address = f12.bools[33] != 0;
                    out.synchronization2 = f13.bools[1] != 0;
                    out.dynamic_rendering = f13.bools[3] != 0;
                }

                if let Some(qf_fn) = vk_q_props {
                    let mut qc: u32 = 0;
                    qf_fn(pd, &mut qc, core::ptr::null_mut());
                    out.queue_family_count = qc;
                }
                if let Some(mp_fn) = vk_mem_props {
                    let mut mp: VkPhysicalDeviceMemoryProperties = core::mem::zeroed();
                    mp_fn(pd, &mut mp);
                    let mut total_bytes = 0u64;
                    for i in 0..(mp.memory_heap_count as usize).min(16) {
                        if (mp.memory_heaps[i].flags & VK_HEAP_DEVICE_LOCAL_BIT) != 0 {
                            total_bytes = total_bytes.saturating_add(mp.memory_heaps[i].size);
                        }
                    }
                    out.device_local_heap_mib = total_bytes / (1024 * 1024);
                }

                if let Some(de_fn) = vk_enum_dext {
                    let mut dc: u32 = 0;
                    if de_fn(pd, core::ptr::null(), &mut dc, core::ptr::null_mut()) == 0 && dc > 0 {
                        let mut exts =
                            vec![core::mem::zeroed::<VkExtensionProperties>(); dc as usize];
                        if de_fn(pd, core::ptr::null(), &mut dc, exts.as_mut_ptr()) == 0 {
                            out.ext_count = dc as usize;
                            out.ext_memory_fd = has_vk_ext(&exts, "VK_KHR_external_memory_fd");
                            out.ext_memory_dma_buf =
                                has_vk_ext(&exts, "VK_EXT_external_memory_dma_buf");
                            out.ext_image_drm_format_modifier =
                                has_vk_ext(&exts, "VK_EXT_image_drm_format_modifier");
                            out.ext_queue_family_foreign =
                                has_vk_ext(&exts, "VK_EXT_queue_family_foreign");
                            out.ext_memory_ahb = has_vk_ext(
                                &exts,
                                "VK_ANDROID_external_memory_android_hardware_buffer",
                            );
                            out.ext_semaphore_fd =
                                has_vk_ext(&exts, "VK_KHR_external_semaphore_fd");
                            out.ext_fence_fd = has_vk_ext(&exts, "VK_KHR_external_fence_fd");
                            out.ext_graphics_pipeline_library =
                                has_vk_ext(&exts, "VK_EXT_graphics_pipeline_library");
                        }
                    }
                }

                if let Some(eb_fn) = vk_ext_buf {
                    let usage = 0x1 | 0x2 | 0x20; // TRANSFER_SRC | TRANSFER_DST | STORAGE
                    for (ht, slot) in [
                        (VK_EXT_MEM_HANDLE_DMA_BUF_EXT, &mut out.dma_buf_features),
                        (VK_EXT_MEM_HANDLE_OPAQUE_FD, &mut out.opaque_fd_features),
                        (VK_EXT_MEM_HANDLE_AHB_ANDROID, &mut out.ahb_features),
                    ] {
                        let bi = VkPhysicalDeviceExternalBufferInfo {
                            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_BUFFER_INFO,
                            p_next: core::ptr::null(),
                            flags: 0,
                            usage,
                            handle_type: ht,
                        };
                        let mut bp = VkExternalBufferProperties {
                            s_type: VK_STRUCTURE_TYPE_EXTERNAL_BUFFER_PROPERTIES,
                            p_next: core::ptr::null_mut(),
                            external_memory_properties: VkExternalMemoryProperties {
                                external_memory_features: 0,
                                export_from_imported_handle_types: 0,
                                compatible_handle_types: 0,
                            },
                        };
                        eb_fn(pd, &bi, &mut bp);
                        *slot = bp.external_memory_properties.external_memory_features;
                    }
                }
                if let Some(es_fn) = vk_ext_sem {
                    for (ht, slot) in [
                        (VK_EXT_SEM_HANDLE_OPAQUE_FD, &mut out.sem_opaque_fd_features),
                        (VK_EXT_SEM_HANDLE_SYNC_FD, &mut out.sem_sync_fd_features),
                    ] {
                        let si = VkPhysicalDeviceExternalSemaphoreInfo {
                            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_SEMAPHORE_INFO,
                            p_next: core::ptr::null(),
                            handle_type: ht,
                        };
                        let mut sp = VkExternalSemaphoreProperties {
                            s_type: VK_STRUCTURE_TYPE_EXTERNAL_SEMAPHORE_PROPERTIES,
                            p_next: core::ptr::null_mut(),
                            export_from_imported_handle_types: 0,
                            compatible_handle_types: 0,
                            external_semaphore_features: 0,
                        };
                        es_fn(pd, &si, &mut sp);
                        *slot = sp.external_semaphore_features;
                    }
                }
                if let Some(ef_fn) = vk_ext_fen {
                    for (ht, slot) in [
                        (VK_EXT_FENCE_HANDLE_OPAQUE_FD, &mut out.fence_opaque_fd_features),
                        (VK_EXT_FENCE_HANDLE_SYNC_FD, &mut out.fence_sync_fd_features),
                    ] {
                        let fi = VkPhysicalDeviceExternalFenceInfo {
                            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_FENCE_INFO,
                            p_next: core::ptr::null(),
                            handle_type: ht,
                        };
                        let mut fp = VkExternalFenceProperties {
                            s_type: VK_STRUCTURE_TYPE_EXTERNAL_FENCE_PROPERTIES,
                            p_next: core::ptr::null_mut(),
                            export_from_imported_handle_types: 0,
                            compatible_handle_types: 0,
                            external_fence_features: 0,
                        };
                        ef_fn(pd, &fi, &mut fp);
                        *slot = fp.external_fence_features;
                    }
                }
            }
        }
        vk_destroy(instance, core::ptr::null());
    }
    out
}

fn probe_egl() -> EglProbe {
    let mut out = EglProbe::default();
    unsafe {
        let egl = dlopen(b"libEGL.so\0".as_ptr() as *const c_char, RTLD_LAZY);
        let gl = dlopen(b"libGLESv2.so\0".as_ptr() as *const c_char, RTLD_LAZY);
        if egl.is_null() {
            return out;
        }
        macro_rules! sym_opt {
            ($lib:expr, $name:expr) => {{
                let p = dlsym($lib, $name.as_ptr() as *const c_char);
                (!p.is_null()).then(|| core::mem::transmute_copy(&p))
            }};
        }
        let (
            Some(get_display),
            Some(initialize),
            Some(query_string),
            Some(choose_config),
            Some(create_pbuffer),
            Some(create_ctx),
            Some(make_current),
            Some(destroy_surf),
            Some(destroy_ctx),
            Some(terminate),
        ): (
            Option<extern "C" fn(*mut c_void) -> *mut c_void>,
            Option<extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_uint>,
            Option<extern "C" fn(*mut c_void, c_int) -> *const c_char>,
            Option<extern "C" fn(*mut c_void, *const c_int, *mut *mut c_void, c_int, *mut c_int) -> c_uint>,
            Option<extern "C" fn(*mut c_void, *mut c_void, *const c_int) -> *mut c_void>,
            Option<extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const c_int) -> *mut c_void>,
            Option<extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> c_uint>,
            Option<extern "C" fn(*mut c_void, *mut c_void) -> c_uint>,
            Option<extern "C" fn(*mut c_void, *mut c_void) -> c_uint>,
            Option<extern "C" fn(*mut c_void) -> c_uint>,
        ) = (
            sym_opt!(egl, b"eglGetDisplay\0"),
            sym_opt!(egl, b"eglInitialize\0"),
            sym_opt!(egl, b"eglQueryString\0"),
            sym_opt!(egl, b"eglChooseConfig\0"),
            sym_opt!(egl, b"eglCreatePbufferSurface\0"),
            sym_opt!(egl, b"eglCreateContext\0"),
            sym_opt!(egl, b"eglMakeCurrent\0"),
            sym_opt!(egl, b"eglDestroySurface\0"),
            sym_opt!(egl, b"eglDestroyContext\0"),
            sym_opt!(egl, b"eglTerminate\0"),
        ) else {
            return out;
        };

        let dpy = get_display(EGL_DEFAULT_DISPLAY);
        if dpy == EGL_NO_DISPLAY {
            return out;
        }
        let (mut maj, mut min) = (0, 0);
        if initialize(dpy, &mut maj, &mut min) == 0 {
            return out;
        }
        out.egl_version = format!("{maj}.{min}");
        let exts_p = query_string(dpy, EGL_EXTENSIONS);
        let egl_exts = if exts_p.is_null() {
            String::new()
        } else {
            CStr::from_ptr(exts_p).to_string_lossy().into_owned()
        };
        let has_img_base = has_str_tok(&egl_exts, "EGL_KHR_image_base");
        let mut has_oes_img = false;

        let attrs = [
            EGL_SURFACE_TYPE, EGL_PBUFFER_BIT,
            EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
            EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
            EGL_NONE,
        ];
        let mut cfg: *mut c_void = core::ptr::null_mut();
        let mut ncfg = 0;
        if choose_config(dpy, attrs.as_ptr(), &mut cfg, 1, &mut ncfg) != 0 && ncfg > 0 && !cfg.is_null() {
            let pattrs = [EGL_WIDTH, 16, EGL_HEIGHT, 16, EGL_NONE];
            let cattrs_es3 = [EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE];
            let cattrs_es2 = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
            let ps = create_pbuffer(dpy, cfg, pattrs.as_ptr());
            let mut ctx = create_ctx(dpy, cfg, EGL_NO_CONTEXT, cattrs_es3.as_ptr());
            if ctx == EGL_NO_CONTEXT {
                ctx = create_ctx(dpy, cfg, EGL_NO_CONTEXT, cattrs_es2.as_ptr());
            }
            if ps != EGL_NO_SURFACE && ctx != EGL_NO_CONTEXT && make_current(dpy, ps, ps, ctx) != 0 {
                if !gl.is_null() {
                    let gl_get_string: Option<extern "C" fn(c_uint) -> *const c_char> =
                        sym_opt!(gl, b"glGetString\0");
                    if let Some(gl_get_string) = gl_get_string {
                        let q = |k: c_uint| -> String {
                            let p = gl_get_string(k);
                            if p.is_null() {
                                String::new()
                            } else {
                                CStr::from_ptr(p).to_string_lossy().into_owned()
                            }
                        };
                        out.gl_vendor = q(GL_VENDOR);
                        out.gl_renderer = q(GL_RENDERER);
                        out.gl_version = q(GL_VERSION);
                        has_oes_img = has_str_tok(&q(GL_EXTENSIONS), "GL_OES_EGL_image");
                    }
                }
                let _ = make_current(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
            }
            if ps != EGL_NO_SURFACE {
                let _ = destroy_surf(dpy, ps);
            }
            if ctx != EGL_NO_CONTEXT {
                let _ = destroy_ctx(dpy, ctx);
            }
        }
        let _ = terminate(dpy);

        out.dmabuf_import =
            has_img_base && has_oes_img && has_str_tok(&egl_exts, "EGL_EXT_image_dma_buf_import");
        out.dmabuf_modifiers =
            out.dmabuf_import && has_str_tok(&egl_exts, "EGL_EXT_image_dma_buf_import_modifiers");
        out.ahb_interop = has_img_base
            && has_oes_img
            && has_str_tok(&egl_exts, "EGL_ANDROID_image_native_buffer")
            && has_str_tok(&egl_exts, "EGL_ANDROID_get_native_client_buffer");
        out.native_fence_sync = has_str_tok(&egl_exts, "EGL_KHR_fence_sync")
            && has_str_tok(&egl_exts, "EGL_ANDROID_native_fence_sync");
        out.swap_with_damage = has_str_tok(&egl_exts, "EGL_KHR_swap_buffers_with_damage");
        out.buffer_age = has_str_tok(&egl_exts, "EGL_EXT_buffer_age");
        out.presentation_time = has_str_tok(&egl_exts, "EGL_ANDROID_presentation_time");
    }
    out
}

fn detect_caps() -> GpuCaps {
    let kgsl_rw = can_open_rw("/dev/kgsl-3d0");
    let dma_heap_r = can_open_r("/dev/dma_heap/system");
    let mali_rw = can_open_rw("/dev/mali0");
    let dri_render_rw = can_open_rw("/dev/dri/renderD128");
    let vk = probe_vulkan();
    let egl = probe_egl();
    let (path, backend, hardware_accelerated, venus_supported, fallback_reason, mut workarounds) =
        select_backend(kgsl_rw, mali_rw, &vk, &egl);
    let turnip_present = Path::new("/usr/lib/aarch64-linux-gnu/libvulkan_freedreno.so").exists()
        || Path::new("/usr/share/vulkan/icd.d/freedreno_icd.aarch64.json").exists();
    if kgsl_rw && backend == "turnip-zink-kgsl" && !turnip_present {
        workarounds.push("turnip-driver-not-staged");
    }
    let _ = VK_EXT_SYNC_EXPORTABLE | VK_EXT_SYNC_IMPORTABLE;
    GpuCaps {
        path,
        backend,
        proxy_status: "stub",
        hardware_accelerated,
        kgsl_rw,
        dma_heap_r,
        mali_rw,
        dri_render_rw,
        venus_supported,
        fallback_reason,
        workarounds,
        vk,
        egl,
    }
}

fn write_diag_file(run_dir: &str, json: &str) {
    let dir = Path::new(run_dir);
    let tmp = dir.join("gpu-probe.json.tmp");
    let dst = dir.join("gpu-probe.json");
    if fs::write(&tmp, json.as_bytes()).is_ok() {
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644));
        let _ = fs::rename(&tmp, &dst);
    }
}

fn verify_peer(stream: &UnixStream, expected_uid: u32) -> bool {
    let mut cred = UCred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = core::mem::size_of::<UCred>() as u32;
    let rc = unsafe {
        getsockopt(
            stream.as_raw_fd(),
            SOL_SOCKET,
            SO_PEERCRED,
            &mut cred as *mut UCred as *mut u8,
            &mut len,
        )
    };
    let ok = rc == 0 && len as usize == core::mem::size_of::<UCred>() && cred.uid == expected_uid;
    if !ok {
        eprintln!(
            "gpu-host: rejected peer pid={} uid={} (expected uid={}, rc={rc}, len={len})",
            cred.pid, cred.uid, expected_uid
        );
    }
    ok
}

fn handle_client(mut stream: UnixStream, caps: GpuCaps) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut hdr = [0u8; 8];
    while stream.read_exact(&mut hdr).is_ok() {
        if hdr[0..4] != MAGIC {
            break;
        }
        let cmd = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        let payload = match cmd {
            CMD_GET_CAPS => format!("{}\n", format_caps_json(&caps)),
            CMD_PING => "PONG\n".to_string(),
            _ => "ERR_UNKNOWN_CMD\n".to_string(),
        };
        let bytes = payload.as_bytes();
        stream.write_all(&(bytes.len() as u32).to_le_bytes())?;
        stream.write_all(bytes)?;
        stream.flush()?;
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let caps = detect_caps();
    let json = format_caps_json(&caps);

    if args.iter().any(|a| a == "--probe") {
        println!("{json}");
        return;
    }

    let mut run_dir = String::from("/tmp/droidlinux-run");
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--run-dir" && i + 1 < args.len() {
            i += 1;
            run_dir = args[i].clone();
        } else if args[i] == "-h" || args[i] == "--help" {
            println!("Usage: gpu-host [--probe | --run-dir DIR]");
            return;
        }
        i += 1;
    }

    fs::create_dir_all(&run_dir).expect("create run_dir");
    fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700)).expect("chmod run_dir");
    write_diag_file(&run_dir, &json);
    let sock_path = format!("{run_dir}/gpu-host.sock");
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind gpu-host.sock");
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o700)).expect("chmod socket");
    let uid = unsafe { geteuid() };
    eprintln!(
        "gpu-host: listening on {sock_path} (path={}, backend={}, hw={}, kgsl_rw={}, dma_heap_r={}, venus_ok={}, proxy={}, device={}, vulkan={}.{}.{}, egl={})",
        caps.path,
        caps.backend,
        caps.hardware_accelerated,
        caps.kgsl_rw,
        caps.dma_heap_r,
        caps.venus_supported,
        caps.proxy_status,
        caps.vk.device_name,
        caps.vk.api_major,
        caps.vk.api_minor,
        caps.vk.api_patch,
        caps.egl.egl_version,
    );

    for conn in listener.incoming() {
        if let Ok(stream) = conn {
            if !verify_peer(&stream, uid) {
                continue;
            }
            if ACTIVE_CLIENTS.fetch_add(1, Ordering::AcqRel) >= MAX_GPU_CLIENTS {
                ACTIVE_CLIENTS.fetch_sub(1, Ordering::AcqRel);
                eprintln!("gpu-host: rejecting client (cap {MAX_GPU_CLIENTS} reached)");
                continue;
            }
            let c = caps.clone();
            thread::spawn(move || {
                let _ = handle_client(stream, c);
                ACTIVE_CLIENTS.fetch_sub(1, Ordering::AcqRel);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_adreno_vk() -> VulkanProbe {
        VulkanProbe {
            device_name: "Adreno \"830\"".into(),
            vendor_id: 0x5143,
            device_id: 0x44050001,
            api_major: 1,
            api_minor: 3,
            api_patch: 284,
            ext_memory_fd: true,
            ext_queue_family_foreign: true,
            ext_memory_ahb: true,
            ext_semaphore_fd: true,
            ext_fence_fd: true,
            opaque_fd_features: 0x7,
            ahb_features: 0x6,
            sem_sync_fd_features: 0x3,
            fence_sync_fd_features: 0x3,
            ..Default::default()
        }
    }

    fn sample_android_egl() -> EglProbe {
        EglProbe {
            egl_version: "1.5".into(),
            gl_renderer: "Adreno (TM) 830".into(),
            gl_version: "OpenGL ES 3.2".into(),
            ahb_interop: true,
            native_fence_sync: true,
            swap_with_damage: true,
            presentation_time: true,
            ..Default::default()
        }
    }

    #[test]
    fn rejects_venus_on_stock_adreno_830_and_selects_turnip_path_a() {
        let vk = sample_adreno_vk();
        let egl = sample_android_egl();
        assert!(!venus_host_supported(&vk));
        let (path, backend, hw, venus_ok, _, wa) = select_backend(true, false, &vk, &egl);
        assert_eq!((path, backend, hw, venus_ok), ("A", "turnip-zink-kgsl", true, false));
        assert!(wa.contains(&"reject-venus-missing-dmabuf"));
        assert!(wa.contains(&"sync-fd-only-external-sync"));
        assert!(wa.contains(&"disable-buffer-age"));
    }

    #[test]
    fn selects_host_direct_gpu_when_no_kgsl_but_ahb_and_fence_present() {
        let vk = sample_adreno_vk();
        let egl = sample_android_egl();
        let (path, backend, hw, venus_ok, fb, _) = select_backend(false, true, &vk, &egl);
        assert_eq!((path, backend, hw, venus_ok), ("B", "host-direct-gpu", true, false));
        assert!(fb.unwrap_or_default().contains("venus_supported=false"));
    }

    #[test]
    fn falls_back_honestly_to_software_when_no_hw_path() {
        let vk = VulkanProbe {
            device_type: 4,
            device_name: "llvmpipe".into(),
            ..Default::default()
        };
        let egl = EglProbe::default();
        let (path, backend, hw, _, _, _) = select_backend(false, false, &vk, &egl);
        assert_eq!((path, backend, hw), ("B", "llvmpipe-software", false));
    }

    #[test]
    fn format_caps_json_preserves_legacy_keys_and_escapes() {
        let vk = sample_adreno_vk();
        let egl = sample_android_egl();
        let caps = GpuCaps {
            path: "A",
            backend: "turnip-zink-kgsl",
            proxy_status: "stub",
            hardware_accelerated: true,
            kgsl_rw: true,
            dma_heap_r: true,
            mali_rw: false,
            dri_render_rw: false,
            venus_supported: false,
            fallback_reason: None,
            workarounds: vec!["disable-buffer-age"],
            vk,
            egl,
        };
        let j = format_caps_json(&caps);
        assert!(j.contains("\"path\":\"A\""));
        assert!(j.contains("\"kgsl_rw\":true"));
        assert!(j.contains("\"dma_heap_r\":true"));
        assert!(j.contains("\"venus_supported\":false"));
        assert!(j.contains("\"swap_with_damage\":true"));
        assert!(j.contains("\"presentation_time\":true"));
        assert!(j.contains("\"device\":\"Adreno \\\"830\\\"\""));
    }
}
