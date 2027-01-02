// SPDX-License-Identifier: MIT OR Apache-2.0
//! Auxiliary `calloop` Unix-socket bridge (`ahb-bridge.sock`, `0600`, `SO_PEERCRED`)
//! owned strictly by DroidLinux's Android platform adapter.

use std::cell::RefCell;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::rc::Rc;

use dl_compositor::server::{sync_output_to_surface, verify_peer_same_uid};
use dl_compositor::{AuxLoopSetup, DlCompositorState, HostEvent, PresenterBackend};
use dl_core::WindowId;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction};

use crate::dmabuf_android::{send_fd_with_tag, AhbFrameHeader, AHB_BRIDGE_SOCKET, AHB_HEADER_BYTES};
use crate::renderer_android::AndroidEglPresenter;

#[derive(Default)]
struct AhbClientState {
    hdr_buf: [u8; AHB_HEADER_BYTES],
    hdr_filled: usize,
}

pub fn make_ahb_aux_hook() -> AuxLoopSetup {
    Box::new(
        |run_dir: &Path,
         loop_handle: LoopHandle<'static, DlCompositorState>,
         presenter: Rc<RefCell<Option<Box<dyn PresenterBackend>>>>| {
            let ahb_path = run_dir.join(AHB_BRIDGE_SOCKET);
            if ahb_path.exists() {
                fs::remove_file(&ahb_path)?;
            }
            let listener = UnixListener::bind(&ahb_path)?;
            listener.set_nonblocking(true)?;
            let _ = fs::set_permissions(&ahb_path, fs::Permissions::from_mode(0o600));

            let lh_client = loop_handle.clone();
            loop_handle
                .insert_source(
                    Generic::new(listener, Interest::READ, Mode::Level),
                    move |_, sock, _st| {
                        loop {
                            match sock.accept() {
                                Ok((stream, _)) => {
                                    if !verify_peer_same_uid(&stream) {
                                        continue;
                                    }
                                    let _ = stream.set_nonblocking(true);
                                    let pres_client = Rc::clone(&presenter);
                                    let mut client_state = AhbClientState::default();
                                    let _ = lh_client.insert_source(
                                        Generic::new(stream, Interest::READ, Mode::Level),
                                        move |_, client, st| {
                                            Ok(handle_ahb_client_readable(
                                                client,
                                                &mut client_state,
                                                &pres_client,
                                                st,
                                            ))
                                        },
                                    );
                                }
                                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                                Err(_) => break,
                            }
                        }
                        Ok(PostAction::Continue)
                    },
                )
                .map_err(|e| io::Error::other(format!("insert ahb listener: {e}")))?;

            let cleanup_path = ahb_path;
            Ok(Box::new(move || {
                let _ = fs::remove_file(&cleanup_path);
            }) as Box<dyn FnOnce()>)
        },
    )
}

fn handle_ahb_client_readable(
    mut client: &UnixStream,
    client_state: &mut AhbClientState,
    presenter: &Rc<RefCell<Option<Box<dyn PresenterBackend>>>>,
    st: &mut DlCompositorState,
) -> PostAction {
    // Keep the socket strictly nonblocking so a slow peer can never stall `calloop`.
    while client_state.hdr_filled < AHB_HEADER_BYTES {
        match client.read(&mut client_state.hdr_buf[client_state.hdr_filled..]) {
            Ok(0) => {
                if client_state.hdr_filled > 0 {
                    st.emit(HostEvent::Error("ahb read header: unexpected eof".into()));
                }
                return PostAction::Remove;
            }
            Ok(n) => {
                client_state.hdr_filled += n;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                return PostAction::Continue;
            }
            Err(e) => {
                st.emit(HostEvent::Error(format!("ahb read header: {e}")));
                return PostAction::Remove;
            }
        }
    }
    let hdr_buf = client_state.hdr_buf;
    client_state.hdr_filled = 0;

    let hdr = match AhbFrameHeader::decode(&hdr_buf) {
        Ok(h) => h,
        Err(err) => {
            let _ = client.write_all(&[0, 0, 0, 0]);
            st.emit(HostEvent::Error(format!("ahb header: {err}")));
            return PostAction::Remove;
        }
    };
    if hdr.width == 0 || hdr.height == 0 {
        let _ = client.write_all(&[0, 0, 0, 0]);
        st.emit(HostEvent::Error(format!(
            "ahb header: invalid dimensions {}x{}",
            hdr.width, hdr.height
        )));
        return PostAction::Remove;
    }

    let mut slot = presenter.borrow_mut();
    let Some(ref mut boxed) = *slot else {
        let _ = client.write_all(&[0, 0, 0, 0]);
        return PostAction::Remove;
    };
    let Some(p) = boxed.as_any_mut().downcast_mut::<AndroidEglPresenter>() else {
        let _ = client.write_all(&[0, 0, 0, 0]);
        return PostAction::Remove;
    };
    if !p.has_surface() {
        let _ = client.write_all(&[0, 0, 0, 0]);
        return PostAction::Remove;
    }
    let win_id = WindowId(hdr.window_id);
    if st.wm.window(win_id).is_none() {
        let _ = client.write_all(&[0, 0, 0, 0]);
        st.emit(HostEvent::Error(format!(
            "ahb reject: unknown window_id {}",
            hdr.window_id
        )));
        return PostAction::Remove;
    }
    if let Err(err) = p.import_ahb_frame_from_socket_checked(
        win_id,
        client.as_raw_fd(),
        hdr.has_acquire_fence,
        Some((hdr.width, hdr.height)),
    ) {
        let _ = client.write_all(&[0, 0, 0, 0]);
        st.emit(HostEvent::Error(format!("ahb import: {err}")));
        return PostAction::Remove;
    }
    sync_output_to_surface(p, st);
    p.destroy_buffers(st.take_destroyed_buffers());
    match p.render_scene(st) {
        Ok(true) => {
            st.frames_committed += 1;
            st.emit(HostEvent::FrameCommitted { count: st.frames_committed });
        }
        Ok(false) => {}
        Err(err) => {
            let _ = client.write_all(&[0, 0, 0, 0]);
            st.emit(HostEvent::Error(err));
            return PostAction::Remove;
        }
    }
    let rel_fence = p.export_release_fence();
    if client.write_all(&[1, rel_fence.is_some() as u8, 0, 0]).is_err() {
        return PostAction::Remove;
    }
    if let Some(ref rf) = rel_fence {
        if send_fd_with_tag(client.as_raw_fd(), 1, rf.as_raw_fd()).is_err() {
            return PostAction::Remove;
        }
    }
    PostAction::Continue
}

#[cfg(test)]
mod tests {
    use super::*;
    use dl_core::{
        DisplayCapabilities, GraphicsCapabilities, InputCapabilities, Insets,
        IntegrationCapabilities, OutputInfo, PlatformCapabilities, Rotation, Size,
        SystemCapabilities,
    };
    use dl_compositor::DlCompositorServer;

    #[test]
    fn ahb_bridge_socket_lifecycle_and_peer_check() {
        let run_dir = std::env::temp_dir().join(format!("dl-ahb-srv-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&run_dir);
        static TEST_XKB_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        let xkb_root = TEST_XKB_DIR.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("dl-gles-xkb-shared-{}", std::process::id()));
            dl_compositor::keymap::ensure_xkb_config_root(&dir).expect("ensure xkb").expect("xkb root")
        });
        std::env::set_var("XKB_CONFIG_ROOT", xkb_root);
        let output_info = OutputInfo::from_physical(
            1, Size::new(720, 1280), 120, 60_000, Rotation::Normal, Insets::zero(),
        );
        let caps = PlatformCapabilities {
            graphics: GraphicsCapabilities {
                hardware_acceleration: true,
                dmabuf_import: false,
                explicit_sync: true,
                blur_supported: true,
            },
            display: DisplayCapabilities {
                rotation: true, multiple_outputs: false, refresh_rate_control: false, safe_area_insets: true,
            },
            input: InputCapabilities { touch: true, pointer: true, keyboard: true, stylus: false },
            system: SystemCapabilities { audio: false, networking: false, battery: false, notifications: false },
            integration: IntegrationCapabilities { clipboard: false, ime: false, file_portal: false },
        };
        let srv = DlCompositorServer::new(&run_dir, "wayland-0", output_info, caps, None)
            .expect("create DlCompositorServer")
            .with_presenter_factory(crate::android_presenter_factory())
            .with_aux_hook(make_ahb_aux_hook());
        let handle = srv.handle();
        let ahb_sock = run_dir.join(AHB_BRIDGE_SOCKET);
        let join = std::thread::spawn(move || srv.run().expect("server run"));

        // Wait briefly for aux hook to bind the socket on the loop thread.
        for _ in 0..50 {
            if ahb_sock.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(ahb_sock.exists(), "ahb-bridge.sock must be created");
        let mode = fs::metadata(&ahb_sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "ahb-bridge.sock must be mode 0600");

        let mut client = UnixStream::connect(&ahb_sock).expect("connect ahb-bridge.sock");
        client.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
        let hdr = AhbFrameHeader { window_id: 1, width: 64, height: 64, has_acquire_fence: false };
        client.write_all(&hdr.encode()).expect("write header");
        let mut reply = [9u8; 4];
        client.read_exact(&mut reply).expect("read reply");
        assert_eq!(reply, [0, 0, 0, 0], "no active EGL surface must cleanly reject AHB frame");

        handle.shutdown();
        join.join().expect("server thread join");
        assert!(!ahb_sock.exists(), "ahb-bridge.sock must be removed on shutdown");
        let _ = fs::remove_dir_all(&run_dir);
    }
}
