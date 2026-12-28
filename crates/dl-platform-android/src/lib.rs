// SPDX-License-Identifier: MIT OR Apache-2.0
//! `dl-platform-android`: Android-only graphics, `AHardwareBuffer`, `EGLImage`, and
//! explicit native fence synchronization adapter owned by `DroidLinux`.

pub mod ahb_bridge;
pub mod dmabuf_android;
pub mod renderer_android;

pub use ahb_bridge::make_ahb_aux_hook;
pub use dmabuf_android::{
    send_fd_with_tag, wait_fence_fd, AhbFrameHeader, AhbProducer, AndroidZeroCopyCaps,
    DmabufAndroidApi, RawAhbTex, AHB_BRIDGE_SOCKET, AHB_HEADER_BYTES,
};
pub use renderer_android::AndroidEglPresenter;

/// Returns a `PresenterFactory` plugging `AndroidEglPresenter` into `DlCompositorServer`.
pub fn android_presenter_factory() -> dl_compositor::PresenterFactory {
    Box::new(|output, mode| {
        AndroidEglPresenter::new(output, mode)
            .map(|p| Box::new(p) as Box<dyn dl_compositor::PresenterBackend>)
    })
}
