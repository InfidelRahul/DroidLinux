//! DroidLinux `wayland-bridge` library exporting the Wayland compositor,
//! `AAudio` PCM bridge, and `VA-API`/`AMediaCodec` video decode bridge.

pub mod audio_bridge;
pub mod compositor;
pub mod vaapi_bridge;
pub mod wire;

pub use compositor::{
    DisplayConfig, FrameCallback, FramePayload, InputEvent, ToplevelInfo, WaylandCompositor,
    WindowCallback,
};
