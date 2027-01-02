//! DroidLinux `wayland-bridge` library exporting the `AAudio` PCM bridge,
//! `VA-API`/`AMediaCodec` video decode bridge, and (dev-only) legacy compositor.

pub mod audio_bridge;
#[cfg(feature = "legacy-compositor")]
pub mod compositor;
pub mod vaapi_bridge;
pub mod wire;

#[cfg(feature = "legacy-compositor")]
pub use compositor::{
    DisplayConfig, FrameCallback, FramePayload, InputEvent, ToplevelInfo, WaylandCompositor,
    WindowCallback,
};
