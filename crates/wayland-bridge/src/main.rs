//! Standalone `wayland-bridge` daemon serving `wayland-0`, `aaudio.sock`, and `vaapi.sock`.

use std::sync::Arc;
use std::thread;

use wayland_bridge::audio_bridge::run_audio_bridge;
use wayland_bridge::vaapi_bridge::run_vaapi_bridge;
use wayland_bridge::{DisplayConfig, FramePayload, WaylandCompositor};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut run_dir = String::from("/tmp/droidlinux-run");
    let mut cfg = DisplayConfig::default();
    let mut enable_audio = true;
    let mut enable_vaapi = true;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--run-dir" if i + 1 < args.len() => { i += 1; run_dir = args[i].clone(); }
            "--width" if i + 1 < args.len() => { i += 1; cfg.width = args[i].parse().unwrap_or(1920); }
            "--height" if i + 1 < args.len() => { i += 1; cfg.height = args[i].parse().unwrap_or(1080); }
            "--refresh" if i + 1 < args.len() => { i += 1; cfg.refresh_mhz = args[i].parse::<u32>().unwrap_or(60) * 1000; }
            "--seamless" => cfg.seamless_mode = true,
            "--enable-dmabuf" => cfg.enable_dmabuf = true,
            "--no-audio" => enable_audio = false,
            "--no-vaapi" => enable_vaapi = false,
            "-h" | "--help" => {
                println!(
                    "Usage: wayland-bridge [--run-dir DIR] [--width W] [--height H] [--refresh HZ] [--seamless] [--no-audio] [--no-vaapi]"
                );
                return;
            }
            other => {
                eprintln!("wayland-bridge: unknown arg: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let comp = WaylandCompositor::new(&run_dir, cfg).unwrap_or_else(|e| {
        eprintln!("wayland-bridge: init failed: {e}");
        std::process::exit(1);
    });
    comp.set_frame_callback(Arc::new(|frame| match frame {
        FramePayload::Shm { surface_id, width, height, stride, .. } => {
            eprintln!("wayland-bridge: shm commit surf={surface_id} {width}x{height} stride={stride}");
        }
        FramePayload::DmaBuf { surface_id, width, height, modifier, .. } => {
            eprintln!("wayland-bridge: dmabuf commit surf={surface_id} {width}x{height} mod=0x{modifier:x}");
        }
    }));

    if enable_audio {
        let dir = run_dir.clone();
        thread::spawn(move || {
            if let Err(e) = run_audio_bridge(&dir) {
                eprintln!("aaudio-bridge error: {e}");
            }
        });
    }
    if enable_vaapi {
        let dir = run_dir.clone();
        thread::spawn(move || {
            if let Err(e) = run_vaapi_bridge(&dir) {
                eprintln!("vaapi-bridge error: {e}");
            }
        });
    }

    if let Err(e) = comp.run() {
        eprintln!("wayland-bridge: compositor stopped: {e}");
        std::process::exit(1);
    }
}
