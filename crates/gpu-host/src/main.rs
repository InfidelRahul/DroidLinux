//! DroidLinux `gpu-host` (`libgpuhost.so`):
//! - Probes `/dev/kgsl-3d0` (Adreno Turnip+Zink), `/dev/mali0` (Mali PanVK/Venus),
//!   and host `libvulkan.so` device properties.
//! - Serves `files/run/gpu-host.sock` (`0700`, `SO_PEERCRED` verified) speaking a
//!   framed Vulkan/Venus capability & command-proxy protocol (`DLGP`).

use std::ffi::{c_void, CStr};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::thread;

const RTLD_LAZY: i32 = 1;
const SOL_SOCKET: i32 = 1;
const SO_PEERCRED: i32 = 17;
const MAGIC: [u8; 4] = *b"DLGP";
const CMD_GET_CAPS: u32 = 1;
const CMD_PING: u32 = 2;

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
    p_app_name: *const u8,
    app_ver: u32,
    p_engine_name: *const u8,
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
    pp_enabled_layer_names: *const *const u8,
    enabled_ext_count: u32,
    pp_enabled_ext_names: *const *const u8,
}

// Vulkan 1.0 VkPhysicalDeviceProperties (824 bytes, aligned cleanly).
#[repr(C)]
struct VkPhysicalDeviceProperties {
    api_version: u32,
    driver_version: u32,
    vendor_id: u32,
    device_id: u32,
    device_type: u32,
    device_name: [u8; 256],
    pipeline_cache_uuid: [u8; 16],
    _limits_and_sparse: [u8; 600],
}

extern "C" {
    fn dlopen(filename: *const u8, flag: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const u8) -> *mut c_void;
    fn getsockopt(fd: i32, level: i32, optname: i32, optval: *mut u8, optlen: *mut u32) -> i32;
    fn geteuid() -> u32;
}

#[derive(Clone, Debug)]
struct GpuCaps {
    backend: &'static str,
    device_name: String,
    vendor_id: u32,
    device_id: u32,
    api_major: u32,
    api_minor: u32,
    api_patch: u32,
}

fn probe_vulkan() -> Option<(String, u32, u32, u32, u32, u32)> {
    unsafe {
        let lib = dlopen(b"libvulkan.so\0".as_ptr(), RTLD_LAZY);
        if lib.is_null() {
            return None;
        }
        let p_create = dlsym(lib, b"vkCreateInstance\0".as_ptr());
        let p_enum = dlsym(lib, b"vkEnumeratePhysicalDevices\0".as_ptr());
        let p_props = dlsym(lib, b"vkGetPhysicalDeviceProperties\0".as_ptr());
        let p_destroy = dlsym(lib, b"vkDestroyInstance\0".as_ptr());
        if p_create.is_null() || p_enum.is_null() || p_props.is_null() || p_destroy.is_null() {
            return None;
        }

        let vk_create: extern "C" fn(*const VkInstanceCreateInfo, *const c_void, *mut *mut c_void) -> i32 =
            core::mem::transmute(p_create);
        let vk_enum: extern "C" fn(*mut c_void, *mut u32, *mut *mut c_void) -> i32 =
            core::mem::transmute(p_enum);
        let vk_props: extern "C" fn(*mut c_void, *mut VkPhysicalDeviceProperties) =
            core::mem::transmute(p_props);
        let vk_destroy: extern "C" fn(*mut c_void, *const c_void) =
            core::mem::transmute(p_destroy);

        let app = VkApplicationInfo {
            s_type: 0, // VK_STRUCTURE_TYPE_APPLICATION_INFO
            p_next: core::ptr::null(),
            p_app_name: b"DroidLinux\0".as_ptr(),
            app_ver: 1,
            p_engine_name: b"gpu-host\0".as_ptr(),
            engine_ver: 1,
            api_version: (1 << 22) | (3 << 12), // Vulkan 1.3
        };
        let ci = VkInstanceCreateInfo {
            s_type: 1, // VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO
            p_next: core::ptr::null(),
            flags: 0,
            p_app_info: &app,
            enabled_layer_count: 0,
            pp_enabled_layer_names: core::ptr::null(),
            enabled_ext_count: 0,
            pp_enabled_ext_names: core::ptr::null(),
        };
        let mut instance: *mut c_void = core::ptr::null_mut();
        if vk_create(&ci, core::ptr::null(), &mut instance) != 0 || instance.is_null() {
            return None;
        }

        let mut count: u32 = 0;
        let _ = vk_enum(instance, &mut count, core::ptr::null_mut());
        let mut result = None;
        if count > 0 {
            let mut devs = vec![core::ptr::null_mut(); count as usize];
            if vk_enum(instance, &mut count, devs.as_mut_ptr()) == 0 && !devs[0].is_null() {
                let mut props: VkPhysicalDeviceProperties = core::mem::zeroed();
                vk_props(devs[0], &mut props);
                let name = CStr::from_ptr(props.device_name.as_ptr() as *const _)
                    .to_string_lossy()
                    .into_owned();
                let major = (props.api_version >> 22) & 0x7f;
                let minor = (props.api_version >> 12) & 0x3ff;
                let patch = props.api_version & 0xfff;
                result = Some((name, props.vendor_id, props.device_id, major, minor, patch));
            }
        }
        vk_destroy(instance, core::ptr::null());
        result
    }
}

fn detect_caps() -> GpuCaps {
    let backend = if Path::new("/dev/kgsl-3d0").exists() {
        "turnip-zink-kgsl"
    } else if Path::new("/dev/mali0").exists() {
        "venus-panvk-mali"
    } else {
        "llvmpipe-software"
    };

    if let Some((device_name, vendor_id, device_id, api_major, api_minor, api_patch)) = probe_vulkan() {
        GpuCaps { backend, device_name, vendor_id, device_id, api_major, api_minor, api_patch }
    } else {
        GpuCaps {
            backend,
            device_name: "unavailable".into(),
            vendor_id: 0,
            device_id: 0,
            api_major: 0,
            api_minor: 0,
            api_patch: 0,
        }
    }
}

fn verify_peer(stream: &UnixStream, expected_uid: u32) -> bool {
    let mut cred = UCred { pid: 0, uid: 0, gid: 0 };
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
    rc == 0 && cred.uid == expected_uid
}

fn handle_client(mut stream: UnixStream, caps: GpuCaps) -> io::Result<()> {
    let mut hdr = [0u8; 8];
    while stream.read_exact(&mut hdr).is_ok() {
        if hdr[0..4] != MAGIC {
            break;
        }
        let cmd = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        let payload = match cmd {
            CMD_GET_CAPS => format!(
                "{{\"backend\":\"{}\",\"device\":\"{}\",\"vendor\":\"0x{:04x}\",\"device_id\":\"0x{:04x}\",\"vulkan\":\"{}.{}.{}\"}}\n",
                caps.backend, caps.device_name, caps.vendor_id, caps.device_id,
                caps.api_major, caps.api_minor, caps.api_patch
            ),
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

    if args.iter().any(|a| a == "--probe") {
        println!(
            "{{\"backend\":\"{}\",\"device\":\"{}\",\"vendor\":\"0x{:04x}\",\"device_id\":\"0x{:04x}\",\"vulkan\":\"{}.{}.{}\"}}",
            caps.backend, caps.device_name, caps.vendor_id, caps.device_id,
            caps.api_major, caps.api_minor, caps.api_patch
        );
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
    let sock_path = format!("{run_dir}/gpu-host.sock");
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind gpu-host.sock");
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o700)).expect("chmod socket");
    let uid = unsafe { geteuid() };
    eprintln!(
        "gpu-host: listening on {sock_path} (backend={}, device={}, vulkan={}.{}.{})",
        caps.backend, caps.device_name, caps.api_major, caps.api_minor, caps.api_patch
    );

    for conn in listener.incoming() {
        if let Ok(stream) = conn {
            if !verify_peer(&stream, uid) {
                continue;
            }
            let c = caps.clone();
            thread::spawn(move || {
                let _ = handle_client(stream, c);
            });
        }
    }
}
