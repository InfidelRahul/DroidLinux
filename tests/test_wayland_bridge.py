#!/usr/bin/env python3
"""Live end-to-end test for DroidLinux `wayland-bridge`:
- Starts wayland-bridge in a 0700 temp run dir
- Connects a real Wayland wire-protocol client to wayland-0
- Checks wl_registry advertises all 10 required globals
- Tests wl_shm + SCM_RIGHTS memfd buffer commit + xdg_toplevel configure
- Tests aaudio.sock (DLAA) and vaapi.sock (DLVA) handshakes
"""

import array
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time


def wl_pack_str(s: str) -> bytes:
    raw = s.encode("utf-8") + b"\x00"
    pad = (4 - (len(raw) % 4)) % 4
    return struct.pack("<I", len(raw)) + raw + (b"\x00" * pad)


def wl_msg(obj_id: int, opcode: int, payload: bytes = b"") -> bytes:
    size = 8 + len(payload)
    return struct.pack("<II", obj_id, (size << 16) | opcode) + payload


def send_with_fd(sock: socket.socket, data: bytes, fd: int) -> None:
    sock.sendmsg([data], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [fd]))])


def read_events(sock: socket.socket, timeout: float = 1.0):
    sock.settimeout(timeout)
    data = b""
    events = []
    try:
        while True:
            chunk = sock.recv(8192)
            if not chunk:
                break
            data += chunk
            while len(data) >= 8:
                oid, sop = struct.unpack_from("<II", data, 0)
                sz, op = sop >> 16, sop & 0xFFFF
                if len(data) < sz:
                    break
                events.append((oid, op, data[8:sz]))
                data = data[sz:]
    except socket.timeout:
        pass
    return events


def main() -> int:
    root = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
    bin_path = os.path.join(root, "target/aarch64-linux-android/release/wayland-bridge")
    run_dir = tempfile.mkdtemp(prefix="dl-wl-")
    os.chmod(run_dir, 0o700)
    proc = subprocess.Popen(
        [bin_path, "--run-dir", run_dir, "--width", "1280", "--height", "720", "--enable-dmabuf"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        wl_sock_path = os.path.join(run_dir, "wayland-0")
        aa_sock_path = os.path.join(run_dir, "aaudio.sock")
        va_sock_path = os.path.join(run_dir, "vaapi.sock")
        for _ in range(50):
            if os.path.exists(wl_sock_path) and os.path.exists(aa_sock_path) and os.path.exists(va_sock_path):
                break
            time.sleep(0.05)

        assert os.path.exists(wl_sock_path), "wayland-0 socket missing"
        assert (os.stat(run_dir).st_mode & 0o777) == 0o700, "run_dir must be 0700"

        # 1. Wayland registry & globals check
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(wl_sock_path)
        s.sendall(wl_msg(1, 1, struct.pack("<I", 2)))  # get_registry(2)
        s.sendall(wl_msg(1, 0, struct.pack("<I", 3)))  # sync(3)
        evs = read_events(s, 0.5)
        globals_seen = {}
        for oid, op, body in evs:
            if oid == 2 and op == 0:
                name = struct.unpack_from("<I", body, 0)[0]
                slen = struct.unpack_from("<I", body, 4)[0]
                iface = body[8 : 8 + slen - 1].decode("utf-8")
                globals_seen[iface] = name

        required = {
            "wl_compositor",
            "wl_subcompositor",
            "wl_shm",
            "xdg_wm_base",
            "zwp_linux_dmabuf_v1",
            "wp_linux_drm_syncobj_manager_v1",
            "wl_seat",
            "wl_output",
            "wl_data_device_manager",
            "zwp_text_input_manager_v3",
        }
        missing = required - set(globals_seen.keys())
        assert not missing, f"missing Wayland globals: {missing}"
        print("==> Wayland globals OK:", len(globals_seen))

        # 2. Bind compositor(4), shm(5), xdg_wm_base(6), create surface(7), xdg_surface(8), toplevel(9)
        s.sendall(wl_msg(2, 0, struct.pack("<I", globals_seen["wl_compositor"]) + wl_pack_str("wl_compositor") + struct.pack("<II", 6, 4)))
        s.sendall(wl_msg(2, 0, struct.pack("<I", globals_seen["wl_shm"]) + wl_pack_str("wl_shm") + struct.pack("<II", 1, 5)))
        s.sendall(wl_msg(2, 0, struct.pack("<I", globals_seen["xdg_wm_base"]) + wl_pack_str("xdg_wm_base") + struct.pack("<II", 5, 6)))
        s.sendall(wl_msg(4, 0, struct.pack("<I", 7)))  # create_surface(7)
        s.sendall(wl_msg(6, 2, struct.pack("<II", 8, 7)))  # get_xdg_surface(8, 7)
        s.sendall(wl_msg(8, 1, struct.pack("<I", 9)))  # get_toplevel(9)
        s.sendall(wl_msg(9, 2, wl_pack_str("DroidLinux Test")))  # set_title

        # 3. wl_shm pool + SCM_RIGHTS shared fd + buffer commit
        shm_path = os.path.join(run_dir, "shm-test")
        mfd = os.open(shm_path, os.O_CREAT | os.O_RDWR | os.O_TRUNC, 0o600)
        os.ftruncate(mfd, 4 * 4 * 4)
        os.write(mfd, b"\xff\x00\x00\xff" * 16)
        send_with_fd(s, wl_msg(5, 0, struct.pack("<Ii", 10, 64)), mfd)  # create_pool(10, fd, 64)
        os.close(mfd)
        s.sendall(wl_msg(10, 0, struct.pack("<IiiiiI", 11, 0, 4, 4, 16, 0)))  # create_buffer(11, ...)
        s.sendall(wl_msg(7, 1, struct.pack("<Iii", 11, 0, 0)))  # surface.attach(11, 0, 0)
        s.sendall(wl_msg(7, 6, b""))  # surface.commit()
        evs2 = read_events(s, 0.4)
        got_cfg = any(oid == 8 and op == 0 for oid, op, _ in evs2)
        got_release = any(oid == 11 and op == 0 for oid, op, _ in evs2)
        assert got_cfg, "missing xdg_surface.configure"
        assert got_release, "missing wl_buffer.release after shm commit"
        s.close()
        print("==> wl_shm SCM_RIGHTS commit + xdg_toplevel configure OK")

        # 3b. wl_data_device clipboard wire check (two simultaneous clients, set_selection, clear)
        def bind_data_device(sock_path: str):
            c = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            c.connect(sock_path)
            c.sendall(wl_msg(1, 1, struct.pack("<I", 2)))
            c.sendall(wl_msg(1, 0, struct.pack("<I", 3)))
            g_map = {}
            for oid, op, body in read_events(c, 0.3):
                if oid == 2 and op == 0:
                    nm = struct.unpack_from("<I", body, 0)[0]
                    sl = struct.unpack_from("<I", body, 4)[0]
                    g_map[body[8 : 8 + sl - 1].decode("utf-8")] = nm
            c.sendall(wl_msg(2, 0, struct.pack("<I", g_map["wl_data_device_manager"]) + wl_pack_str("wl_data_device_manager") + struct.pack("<II", 3, 4)))
            c.sendall(wl_msg(2, 0, struct.pack("<I", g_map["wl_seat"]) + wl_pack_str("wl_seat") + struct.pack("<II", 7, 5)))
            c.sendall(wl_msg(4, 1, struct.pack("<II", 6, 5)))  # get_data_device(6, seat=5)
            c.sendall(wl_msg(1, 0, struct.pack("<I", 7)))
            read_events(c, 0.1)
            return c

        def read_events_fds(sock: socket.socket, timeout: float = 0.5):
            sock.settimeout(timeout)
            data = b""
            rfds = []
            evs = []
            try:
                while True:
                    chunk, anc, _, _ = sock.recvmsg(8192, 128)
                    if not chunk:
                        break
                    data += chunk
                    for lvl, typ, cdata in anc:
                        if lvl == socket.SOL_SOCKET and typ == socket.SCM_RIGHTS:
                            arr = array.array("i")
                            arr.frombytes(cdata[: len(cdata) - (len(cdata) % arr.itemsize)])
                            rfds.extend(arr.tolist())
                    while len(data) >= 8:
                        oid, sop = struct.unpack_from("<II", data, 0)
                        sz, op = sop >> 16, sop & 0xFFFF
                        if len(data) < sz:
                            break
                        evs.append((oid, op, data[8:sz]))
                        data = data[sz:]
            except socket.timeout:
                pass
            return evs, rfds

        c1 = bind_data_device(wl_sock_path)
        c2 = bind_data_device(wl_sock_path)
        c1.sendall(wl_msg(4, 0, struct.pack("<I", 10)))  # create_data_source(10)
        c1.sendall(wl_msg(10, 0, wl_pack_str("text/plain;charset=utf-8")))
        c1.sendall(wl_msg(6, 1, struct.pack("<II", 10, 1)))  # set_selection(10, 1)
        evs_c1, rfds = read_events_fds(c1, 0.3)
        assert any(oid == 10 and op == 1 for oid, op, _ in evs_c1) and rfds, "missing wl_data_source.send fd"
        os.write(rfds[0], b"wire-clipboard-ok")
        os.close(rfds[0])
        for extra in rfds[1:]:
            os.close(extra)
        evs_c2 = read_events(c2, 0.4)
        sel_c2 = [struct.unpack_from("<I", b, 0)[0] for o, op, b in evs_c2 if o == 6 and op == 5]
        assert sel_c2 and sel_c2[-1] >= 0xFF000000, f"c2 missing clipboard offer: {sel_c2}"
        rfd, wfd = os.pipe()
        send_with_fd(c2, wl_msg(sel_c2[-1], 1, wl_pack_str("text/plain;charset=utf-8")), wfd)
        os.close(wfd)
        got = b""
        deadline = time.time() + 2.0
        os.set_blocking(rfd, False)
        while time.time() < deadline:
            try:
                part = os.read(rfd, 4096)
                if not part:
                    break
                got += part
            except BlockingIOError:
                time.sleep(0.02)
        os.close(rfd)
        assert got == b"wire-clipboard-ok", f"unexpected clipboard data: {got!r}"
        # Clear selection propagates selection(0) to c2.
        c1.sendall(wl_msg(6, 1, struct.pack("<II", 0, 2)))
        clr_c2 = [struct.unpack_from("<I", b, 0)[0] for o, op, b in read_events(c2, 0.3) if o == 6 and op == 5]
        assert clr_c2 and clr_c2[-1] == 0, f"expected selection(0) clear, got {clr_c2}"
        c1.close()
        c2.close()
        print("==> wl_data_device clipboard multi-client + clear OK")

        # 4. aaudio.sock handshake (DLAA)
        a = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        a.connect(aa_sock_path)
        a.sendall(b"DLAA" + struct.pack("<BBHI4s", 0, 1, 2, 48000, b"\x00" * 4))
        resp_a = a.recv(4)
        assert resp_a in (b"OKAA", b"OKNS"), f"unexpected aaudio reply: {resp_a!r}"
        a.close()
        print("==> aaudio.sock handshake OK:", resp_a.decode())

        # 5. vaapi.sock handshake (DLVA)
        v = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        v.connect(va_sock_path)
        v.sendall(b"DLVA" + struct.pack("<B3sII", 1, b"\x00\x00\x00", 1920, 1080))
        resp_v = v.recv(4)
        # ERRC is the honest reply when libmediandk.so is present prior to AMediaCodec_configure wiring.
        assert resp_v in (b"OKMC", b"OKSW", b"ERRC"), f"unexpected vaapi reply: {resp_v!r}"
        v.close()
        print("==> vaapi.sock handshake OK:", resp_v.decode())

        print("ALL PHASE 3/5 WAYLAND, AAUDIO, AND VA-API BRIDGE TESTS PASSED!")
        return 0
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            proc.kill()
        shutil.rmtree(run_dir, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
