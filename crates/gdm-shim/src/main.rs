//! DroidLinux `gdm-shim`: opt-in, OS-agnostic `org.gnome.DisplayManager` D-Bus adapter
//! backed by the guest OS's own `greetd` + PAM stack (zero files written into guest rootfs).
//!
//! Only attached by the host when a guest OS contains `gnome-shell`. Other desktop
//! environments (KDE/SDDM, XFCE/LightDM, Sway/Hyprland, plain `gtkgreet`, etc.) ignore it.

#[path = "../../logind-shim/src/dbus_wire.rs"]
mod dbus_wire;

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use dbus_wire::{
    read_message, sasl_client_auth, send_message, DBusMessage, Reader, Writer,
    MSG_ERROR, MSG_METHOD_CALL, MSG_METHOD_RETURN, MSG_SIGNAL,
};

extern "C" {
    fn geteuid() -> u32;
}

const BUS_NAME: &str = "org.gnome.DisplayManager";
const PATH_MANAGER: &str = "/org/gnome/DisplayManager/Manager";
const PATH_SESSION: &str = "/org/gnome/DisplayManager/Session";
const GUEST_PEER_ADDR: &str = "unix:path=/run/android-bridge/gdm-dbus.sock";

const SWITCHEROO_BUS_NAME: &str = "net.hadess.SwitcherooControl";
const PATH_SWITCHEROO: &str = "/net/hadess/SwitcherooControl";
const IFACE_SWITCHEROO: &str = "net.hadess.SwitcherooControl";

const XML_SWITCHEROO: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.DBus.Introspectable"><method name="Introspect"><arg name="data" type="s" direction="out"/></method></interface>
  <interface name="org.freedesktop.DBus.Peer"><method name="Ping"/></interface>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get"><arg name="interface_name" type="s" direction="in"/><arg name="property_name" type="s" direction="in"/><arg name="value" type="v" direction="out"/></method>
    <method name="GetAll"><arg name="interface_name" type="s" direction="in"/><arg name="properties" type="a{sv}" direction="out"/></method>
  </interface>
  <interface name="net.hadess.SwitcherooControl">
    <property name="HasDualGpu" type="b" access="read"/>
    <property name="NumGPUs" type="u" access="read"/>
    <property name="GPUs" type="aa{sv}" access="read"/>
  </interface>
</node>"#;

const IFACE_MANAGER: &str = "org.gnome.DisplayManager.Manager";
const IFACE_GREETER: &str = "org.gnome.DisplayManager.Greeter";
const IFACE_VERIFIER: &str = "org.gnome.DisplayManager.UserVerifier";
const IFACE_PROPS: &str = "org.freedesktop.DBus.Properties";
const IFACE_INTROSPECT: &str = "org.freedesktop.DBus.Introspectable";
const IFACE_PEER: &str = "org.freedesktop.DBus.Peer";

const XML_MANAGER: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.DBus.Introspectable"><method name="Introspect"><arg name="data" type="s" direction="out"/></method></interface>
  <interface name="org.freedesktop.DBus.Peer"><method name="Ping"/></interface>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get"><arg name="interface" type="s" direction="in"/><arg name="property" type="s" direction="in"/><arg name="value" type="v" direction="out"/></method>
    <method name="GetAll"><arg name="interface" type="s" direction="in"/><arg name="props" type="a{sv}" direction="out"/></method>
  </interface>
  <interface name="org.gnome.DisplayManager.Manager">
    <property name="Version" type="s" access="read"/>
    <method name="OpenSession"><arg name="address" type="s" direction="out"/></method>
    <method name="RegisterDisplay"/>
    <method name="RegisterSession"/>
    <method name="OpenReauthenticationChannel"><arg name="username" type="s" direction="in"/><arg name="address" type="s" direction="out"/></method>
  </interface>
</node>"#;

const XML_SESSION: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.DBus.Introspectable"><method name="Introspect"><arg name="data" type="s" direction="out"/></method></interface>
  <interface name="org.freedesktop.DBus.Peer"><method name="Ping"/></interface>
  <interface name="org.gnome.DisplayManager.Greeter">
    <method name="SelectSession"><arg name="session_name" type="s" direction="in"/></method>
    <method name="SelectUser"><arg name="username" type="s" direction="in"/></method>
    <method name="BeginAutoLogin"><arg name="username" type="s" direction="in"/></method>
    <method name="GetTimedLoginDetails"><arg name="enabled" type="b" direction="out"/><arg name="username" type="s" direction="out"/><arg name="delay" type="i" direction="out"/></method>
    <method name="StartSessionWhenReady"><arg name="service_name" type="s" direction="in"/><arg name="should_start_session" type="b" direction="in"/></method>
    <method name="StopConflictingSession"><arg name="session_id" type="s" direction="in"/></method>
    <signal name="SessionOpened"><arg name="service_name" type="s"/><arg name="session_id" type="s"/></signal>
    <signal name="DefaultLanguageNameChanged"><arg name="language_name" type="s"/></signal>
    <signal name="DefaultSessionNameChanged"><arg name="session_name" type="s"/></signal>
    <signal name="SelectedUserChanged"><arg name="username" type="s"/></signal>
    <signal name="TimedLoginRequested"><arg name="username" type="s"/><arg name="delay" type="i"/></signal>
    <signal name="Reauthenticated"><arg name="service_name" type="s"/></signal>
  </interface>
  <interface name="org.gnome.DisplayManager.UserVerifier">
    <method name="EnableExtensions"><arg name="extensions" type="as" direction="in"/></method>
    <method name="BeginVerification"><arg name="service_name" type="s" direction="in"/></method>
    <method name="BeginVerificationForUser"><arg name="service_name" type="s" direction="in"/><arg name="username" type="s" direction="in"/></method>
    <method name="AnswerQuery"><arg name="service_name" type="s" direction="in"/><arg name="answer" type="s" direction="in"/></method>
    <method name="Cancel"/>
    <signal name="ConversationStarted"><arg name="service_name" type="s"/></signal>
    <signal name="ConversationStopped"><arg name="service_name" type="s"/></signal>
    <signal name="Info"><arg name="service_name" type="s"/><arg name="info" type="s"/></signal>
    <signal name="Problem"><arg name="service_name" type="s"/><arg name="problem" type="s"/></signal>
    <signal name="InfoQuery"><arg name="service_name" type="s"/><arg name="query" type="s"/></signal>
    <signal name="SecretInfoQuery"><arg name="service_name" type="s"/><arg name="query" type="s"/></signal>
    <signal name="ServiceUnavailable"><arg name="service_name" type="s"/><arg name="message" type="s"/></signal>
    <signal name="Reset"/>
    <signal name="VerificationComplete"><arg name="service_name" type="s"/></signal>
  </interface>
</node>"#;

struct Config {
    bus_socket: String,
    greetd_socket: String,
    peer_socket: String,
    peer_address: String,
    run_dir: Option<String>,
    rootfs_dir: Option<String>,
    ready_file: Option<String>,
    gpu_name: Option<String>,
    auth_uid: u32,
    switcheroo_only: bool,
}

struct AuthState {
    selected_session: String,
    selected_user: String,
    greetd_sock: Option<UnixStream>,
    awaiting_username: bool,
    active_service: String,
    authenticated: bool,
}

impl AuthState {
    fn close_greetd(&mut self, cancel: bool) {
        if let Some(mut s) = self.greetd_sock.take() {
            if cancel {
                let _ = greetd_rpc(&mut s, "{\"type\":\"cancel_session\"}");
            }
        }
        self.awaiting_username = false;
        self.authenticated = false;
    }
}

struct PeerHandle {
    id: u64,
    stream: UnixStream,
}

struct Shared {
    cfg: Config,
    next_serial: AtomicU32,
    next_peer_id: AtomicU64,
    // GNOME Shell holds separate peer connections for Greeter (OpenSession) and
    // UserVerifier (OpenReauthenticationChannel), so auth state and peer broadcast
    // must be shared across all connected peers.
    auth: Mutex<AuthState>,
    peers: Mutex<Vec<PeerHandle>>,
}

impl Shared {
    fn next_serial(&self) -> u32 {
        self.next_serial.fetch_add(1, Ordering::Relaxed)
    }

    fn send_to_peer(&self, peer_id: u64, msg: &DBusMessage) {
        let mut peers = self.peers.lock().unwrap();
        if let Some(p) = peers.iter_mut().find(|p| p.id == peer_id) {
            if let Err(e) = send_message(&mut p.stream, msg) {
                eprintln!("gdm-shim: send to peer {peer_id} err: {e}");
            }
        }
    }

    fn broadcast_signal(&self, iface: &str, member: &str, sig: &str, body: Vec<u8>) {
        let mut peers = self.peers.lock().unwrap();
        let mut dead = Vec::new();
        for p in peers.iter_mut() {
            let msg = make_signal(self.next_serial(), PATH_SESSION, iface, member, sig, body.clone());
            if let Err(e) = send_message(&mut p.stream, &msg) {
                eprintln!("gdm-shim: broadcast {iface}.{member} to peer {} err: {e}", p.id);
                dead.push(p.id);
            }
        }
        if !dead.is_empty() {
            peers.retain(|p| !dead.contains(&p.id));
        }
    }

    fn emit_s(&self, peer_id: u64, iface: &str, member: &str, s: &str) {
        let mut w = Writer::default();
        w.write_string(s);
        let msg = make_signal(self.next_serial(), PATH_SESSION, iface, member, "s", w.buf);
        self.send_to_peer(peer_id, &msg);
    }

    fn emit_ss(&self, peer_id: u64, iface: &str, member: &str, a: &str, b: &str) {
        let mut w = Writer::default();
        w.write_string(a);
        w.write_string(b);
        let msg = make_signal(self.next_serial(), PATH_SESSION, iface, member, "ss", w.buf);
        self.send_to_peer(peer_id, &msg);
    }

    fn broadcast_ss(&self, iface: &str, member: &str, a: &str, b: &str) {
        let mut w = Writer::default();
        w.write_string(a);
        w.write_string(b);
        self.broadcast_signal(iface, member, "ss", w.buf);
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Extract a string value for `"key":"value"` from a flat JSON object returned by `greetd`.
fn json_get_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut idx = 0usize;
    while let Some(pos) = json[idx..].find(&needle) {
        let mut i = idx + pos + needle.len();
        let bytes = json.as_bytes();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b':' {
            idx = idx + pos + needle.len();
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'"' {
            return None;
        }
        i += 1;
        let mut val = String::new();
        let chars: Vec<char> = json[i..].chars().collect();
        let mut ci = 0usize;
        while ci < chars.len() {
            match chars[ci] {
                '"' => return Some(val),
                '\\' if ci + 1 < chars.len() => {
                    ci += 1;
                    match chars[ci] {
                        '"' => val.push('"'),
                        '\\' => val.push('\\'),
                        '/' => val.push('/'),
                        'n' => val.push('\n'),
                        'r' => val.push('\r'),
                        't' => val.push('\t'),
                        'u' if ci + 4 < chars.len() => {
                            let hex: String = chars[ci + 1..ci + 5].iter().collect();
                            if let Ok(code) = u32::from_str_radix(&hex, 16) {
                                if let Some(ch) = char::from_u32(code) {
                                    val.push(ch);
                                }
                            }
                            ci += 4;
                        }
                        other => val.push(other),
                    }
                }
                other => val.push(other),
            }
            ci += 1;
        }
        return None;
    }
    None
}

fn greetd_rpc(stream: &mut UnixStream, json_payload: &str) -> io::Result<String> {
    let bytes = json_payload.as_bytes();
    let len = (bytes.len() as u32).to_le_bytes();
    stream.write_all(&len)?;
    stream.write_all(bytes)?;
    stream.flush()?;

    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr)?;
    let rlen = u32::from_le_bytes(hdr) as usize;
    if rlen > 1024 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "greetd reply too large"));
    }
    let mut body = vec![0u8; rlen];
    stream.read_exact(&mut body)?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn find_latest_greetd_sock(dir: &Path) -> Option<String> {
    let entries = fs::read_dir(dir).ok()?;
    let mut best: Option<(std::time::SystemTime, String)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("greetd-") && name.ends_with(".sock") {
            let path = entry.path();
            let mtime = fs::symlink_metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            let pstr = path.to_string_lossy().into_owned();
            if best.as_ref().map(|(t, _)| mtime >= *t).unwrap_or(true) {
                best = Some((mtime, pstr));
            }
        }
    }
    best.map(|(_, p)| p)
}

fn resolve_greetd_socket(cfg: &Config) -> String {
    let sock_path = Path::new(&cfg.greetd_socket);
    if sock_path.exists() {
        return cfg.greetd_socket.clone();
    }
    // Search the configured socket's parent first (e.g. guest-run/ in --pid1 mode) so we
    // never pick up a stale greetd-*.sock left behind in <rootfs>/run/ from another boot mode.
    if let Some(parent) = sock_path.parent() {
        if let Some(found) = find_latest_greetd_sock(parent) {
            return found;
        }
    }
    if let Some(root) = &cfg.rootfs_dir {
        let run_dir = Path::new(root).join("run");
        if sock_path.parent() != Some(run_dir.as_path()) {
            if let Some(found) = find_latest_greetd_sock(&run_dir) {
                return found;
            }
        }
    }
    cfg.greetd_socket.clone()
}

fn split_cmd(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), ch) if ch == q => quote = None,
            (None, '"') | (None, '\'') => quote = Some(c),
            (None, ch) if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            (_, '\\') if quote != Some('\'') => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            (_, ch) => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn default_session_name(rootfs: Option<&str>) -> String {
    if let Some(root) = rootfs {
        let dir = Path::new(root).join("usr/share/wayland-sessions");
        if let Ok(entries) = fs::read_dir(dir) {
            let mut names: Vec<String> = entries
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    name.strip_suffix(".desktop").map(String::from)
                })
                .collect();
            names.sort();
            if let Some(first) = names.into_iter().next() {
                return first;
            }
        }
    }
    String::new()
}

fn resolve_session_cmd(rootfs: Option<&str>, selected: &str) -> Vec<String> {
    if let Some(root) = rootfs {
        // 1. Standard greetd environments list (OS-defined session entrypoints).
        let env_path = Path::new(root).join("etc/greetd/environments");
        if let Ok(raw) = fs::read_to_string(env_path) {
            let mut first: Option<Vec<String>> = None;
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let parts = split_cmd(trimmed);
                if parts.is_empty() {
                    continue;
                }
                if !selected.is_empty() && trimmed.contains(selected) {
                    return parts;
                }
                if first.is_none() {
                    first = Some(parts);
                }
            }
            if let Some(cmd) = first {
                return cmd;
            }
        }

        // 2. Standard freedesktop wayland-sessions/*.desktop lookup.
        let ws_dir = Path::new(root).join("usr/share/wayland-sessions");
        let candidate = if !selected.is_empty() {
            let name = selected.strip_suffix(".desktop").unwrap_or(selected);
            let p = ws_dir.join(format!("{name}.desktop"));
            if p.is_file() { Some(p) } else { None }
        } else {
            None
        }
        .or_else(|| {
            let mut files: Vec<_> = fs::read_dir(&ws_dir)
                .ok()?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("desktop"))
                .collect();
            files.sort();
            files.into_iter().next()
        });

        if let Some(desktop) = candidate {
            if let Ok(raw) = fs::read_to_string(desktop) {
                for line in raw.lines() {
                    if let Some(exec_val) = line.trim().strip_prefix("Exec=") {
                        let cleaned: Vec<String> = split_cmd(exec_val.trim())
                            .into_iter()
                            .filter(|tok| !matches!(tok.as_str(), "%f" | "%F" | "%u" | "%U" | "%i" | "%c" | "%k"))
                            .collect();
                        if !cleaned.is_empty() {
                            return cleaned;
                        }
                    }
                }
            }
        }
    }

    vec!["/bin/sh".into(), "-l".into()]
}

fn load_runtime_gpu_env(run_dir: Option<&str>) -> Vec<String> {
    let Some(dir) = run_dir else {
        return Vec::new();
    };
    let path = Path::new(dir).join("gpu/gpu.env");
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && l.contains('='))
        .map(String::from)
        .collect()
}

fn load_switcheroo_gpu_env(run_dir: Option<&str>) -> Vec<String> {
    let entries = load_runtime_gpu_env(run_dir);
    if !entries.iter().any(|e| e == "DROIDLINUX_GPU_PATH=A") {
        return Vec::new();
    }
    let mut flat = Vec::new();
    for kv in entries {
        if let Some((k, v)) = kv.split_once('=') {
            if matches!(k, "VK_DRIVER_FILES" | "GALLIUM_DRIVER" | "MESA_LOADER_DRIVER_OVERRIDE") {
                flat.push(k.to_string());
                flat.push(v.to_string());
            }
        }
    }
    flat
}

fn write_switcheroo_prop(w: &mut Writer, prop: &str, gpu_name: &str, env_kv: &[String]) -> bool {
    match prop {
        "HasDualGpu" => {
            w.write_variant_bool(false);
            true
        }
        "NumGPUs" => {
            w.write_signature("u");
            w.write_u32(1);
            true
        }
        "GPUs" => {
            w.write_signature("aa{sv}");
            w.write_array(8, |arr| {
                arr.write_array(8, |dict| {
                    dict.write_dict_entry("Name", |e| e.write_variant_string(gpu_name));
                    dict.write_dict_entry("Default", |e| e.write_variant_bool(true));
                    dict.write_dict_entry("Discrete", |e| e.write_variant_bool(false));
                    dict.write_dict_entry("Environment", |e| {
                        e.write_signature("as");
                        e.write_array(4, |sa| {
                            for s in env_kv {
                                sa.write_string(s);
                            }
                        });
                    });
                });
            });
            true
        }
        _ => false,
    }
}

fn maybe_wrap_session_cmd(run_dir: Option<&str>, mut cmd: Vec<String>) -> Vec<String> {
    let Some(dir) = run_dir else {
        return cmd;
    };
    let wrapper = Path::new(dir).join("gpu/droidlinux-session-rt");
    if !wrapper.is_file() {
        return cmd;
    }
    let Some(first) = cmd.first() else {
        return cmd;
    };
    let is_legacy_script = matches!(
        first.as_str(),
        "/usr/local/bin/droidlinux-gnome-session"
            | "/usr/local/bin/droidlinux-ubuntu-session"
            | "/usr/local/bin/droidlinux-session"
    );
    if is_legacy_script {
        let mut wrapped = vec!["/bin/bash".into(), "/run/android-bridge/gpu/droidlinux-session-rt".into()];
        wrapped.extend(cmd.drain(1..));
        return wrapped;
    }
    cmd
}

fn make_reply(serial: u32, reply_to: u32, dest: Option<&str>, sig: &str, body: Vec<u8>) -> DBusMessage {
    DBusMessage {
        msg_type: MSG_METHOD_RETURN,
        serial,
        reply_serial: Some(reply_to),
        destination: dest.map(String::from),
        signature: sig.into(),
        body,
        ..Default::default()
    }
}

fn make_error(serial: u32, reply_to: u32, dest: Option<&str>, name: &str, text: &str) -> DBusMessage {
    let mut w = Writer::default();
    w.write_string(text);
    DBusMessage {
        msg_type: MSG_ERROR,
        serial,
        reply_serial: Some(reply_to),
        destination: dest.map(String::from),
        error_name: Some(name.into()),
        signature: "s".into(),
        body: w.buf,
        ..Default::default()
    }
}

fn make_signal(serial: u32, path: &str, iface: &str, member: &str, sig: &str, body: Vec<u8>) -> DBusMessage {
    DBusMessage {
        msg_type: MSG_SIGNAL,
        serial,
        path: Some(path.into()),
        interface: Some(iface.into()),
        member: Some(member.into()),
        signature: sig.into(),
        body,
        ..Default::default()
    }
}

/// GDBus peer-to-peer SASL server handshake: bare `AUTH` probes supported mechanisms
/// (`REJECTED EXTERNAL ANONYMOUS`), followed by `AUTH EXTERNAL ...` or `AUTH ANONYMOUS ...`.
fn sasl_peer_auth(stream: &mut UnixStream) -> io::Result<()> {
    let mut nul = [0u8; 1];
    stream.read_exact(&mut nul)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "auth closed"));
        }
        let trimmed = line.trim();
        if trimmed == "AUTH" {
            stream.write_all(b"REJECTED EXTERNAL ANONYMOUS\r\n")?;
            stream.flush()?;
        } else if trimmed.starts_with("AUTH EXTERNAL") || trimmed.starts_with("AUTH ANONYMOUS") {
            stream.write_all(b"OK 64726f69646c696e757867646d736869\r\n")?;
            stream.flush()?;
        } else if trimmed == "NEGOTIATE_UNIX_FD" {
            stream.write_all(b"ERROR\r\n")?;
            stream.flush()?;
        } else if trimmed == "BEGIN" {
            return Ok(());
        } else {
            stream.write_all(b"REJECTED EXTERNAL ANONYMOUS\r\n")?;
            stream.flush()?;
        }
    }
}

fn handle_greetd_reply(shared: &Shared, peer_id: u64, service: &str, reply: &str) {
    let rtype = json_get_string(reply, "type").unwrap_or_default();
    match rtype.as_str() {
        "auth_message" => {
            let mtype = json_get_string(reply, "auth_message_type").unwrap_or_else(|| "secret".into());
            let msg = json_get_string(reply, "auth_message").unwrap_or_else(|| "Password:".into());
            match mtype.as_str() {
                "secret" => shared.emit_ss(peer_id, IFACE_VERIFIER, "SecretInfoQuery", service, &msg),
                "visible" => shared.emit_ss(peer_id, IFACE_VERIFIER, "InfoQuery", service, &msg),
                "error" => shared.emit_ss(peer_id, IFACE_VERIFIER, "Problem", service, &msg),
                _ => shared.emit_ss(peer_id, IFACE_VERIFIER, "Info", service, &msg),
            }
        }
        "success" => {
            eprintln!("gdm-shim: auth success service={service}; broadcasting SessionOpened");
            {
                let mut auth = shared.auth.lock().unwrap();
                auth.authenticated = true;
            }
            shared.emit_s(peer_id, IFACE_VERIFIER, "VerificationComplete", service);
            // GNOME 50 / libgdm expects SessionOpened(ss): (service_name, session_id).
            // Empty session_id skips conflicting-session lookup and starts immediately.
            shared.broadcast_ss(IFACE_GREETER, "SessionOpened", service, "");
        }
        _ => {
            let desc = json_get_string(reply, "description")
                .unwrap_or_else(|| "Authentication failed".into());
            eprintln!("gdm-shim: auth error: {desc}");
            {
                let mut auth = shared.auth.lock().unwrap();
                auth.close_greetd(true);
            }
            shared.emit_ss(
                peer_id,
                IFACE_VERIFIER,
                "Problem",
                service,
                "Sorry, password authentication didn't work. Please try again.",
            );
            // GNOME Shell's ShellUserVerifier drives retry and unlocking via
            // ConversationStopped (it ignores VerificationFailed on UserVerifier).
            shared.emit_s(peer_id, IFACE_VERIFIER, "ConversationStopped", service);
        }
    }
}

fn begin_for_user(shared: &Shared, peer_id: u64, service: &str, username: &str) {
    eprintln!("gdm-shim: begin_for_user service={service} user={username}");
    let sock_path = resolve_greetd_socket(&shared.cfg);
    let mut s = match UnixStream::connect(&sock_path) {
        Ok(sock) => sock,
        Err(e) => {
            eprintln!("gdm-shim: connect {sock_path} failed: {e}");
            shared.emit_ss(peer_id, IFACE_VERIFIER, "ServiceUnavailable", service, &e.to_string());
            return;
        }
    };
    let req = format!("{{\"type\":\"create_session\",\"username\":{}}}", json_escape(username));
    match greetd_rpc(&mut s, &req) {
        Ok(reply) => {
            {
                let mut auth = shared.auth.lock().unwrap();
                auth.close_greetd(true);
                auth.active_service = service.into();
                auth.selected_user = username.into();
                auth.greetd_sock = Some(s);
            }
            shared.emit_s(peer_id, IFACE_VERIFIER, "ConversationStarted", service);
            handle_greetd_reply(shared, peer_id, service, &reply);
        }
        Err(e) => {
            eprintln!("gdm-shim: create_session failed: {e}");
            shared.auth.lock().unwrap().close_greetd(false);
            shared.emit_ss(peer_id, IFACE_VERIFIER, "ServiceUnavailable", service, &e.to_string());
        }
    }
}

fn handle_peer_connection(mut read_stream: UnixStream, shared: Arc<Shared>) {
    if let Err(e) = sasl_peer_auth(&mut read_stream) {
        eprintln!("gdm-shim: peer SASL auth failed: {e}");
        return;
    }
    let write_stream = match read_stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("gdm-shim: peer clone failed: {e}");
            return;
        }
    };
    let peer_id = shared.next_peer_id.fetch_add(1, Ordering::Relaxed);
    {
        shared.peers.lock().unwrap().push(PeerHandle { id: peer_id, stream: write_stream });
    }
    eprintln!("gdm-shim: peer connected id={peer_id}");

    let default_sess = shared.auth.lock().unwrap().selected_session.clone();
    if !default_sess.is_empty() {
        shared.emit_s(peer_id, IFACE_GREETER, "DefaultSessionNameChanged", &default_sess);
    }
    shared.emit_s(peer_id, IFACE_GREETER, "DefaultLanguageNameChanged", "en_US.UTF-8");

    loop {
        let msg = match read_message(&mut read_stream) {
            Ok(m) => m,
            Err(_) => break,
        };
        if msg.msg_type != MSG_METHOD_CALL {
            continue;
        }
        let iface = msg.interface.as_deref().unwrap_or("");
        let member = msg.member.as_deref().unwrap_or("");

        match (iface, member) {
            (IFACE_PEER, "Ping") => {
                shared.send_to_peer(peer_id, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
            }
            (IFACE_INTROSPECT, "Introspect") => {
                let mut w = Writer::default();
                w.write_string(XML_SESSION);
                shared.send_to_peer(peer_id, &make_reply(shared.next_serial(), msg.serial, None, "s", w.buf));
            }
            (IFACE_GREETER, "SelectSession") => {
                if let Ok(name) = Reader::new(&msg.body).read_string() {
                    if !name.is_empty() {
                        shared.auth.lock().unwrap().selected_session = name.clone();
                        eprintln!("gdm-shim: selected session: {name}");
                    }
                }
                shared.send_to_peer(peer_id, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
            }
            (IFACE_GREETER, "SelectUser") => {
                if let Ok(u) = Reader::new(&msg.body).read_string() {
                    shared.auth.lock().unwrap().selected_user = u;
                }
                shared.send_to_peer(peer_id, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
            }
            (IFACE_GREETER, "BeginAutoLogin") | (IFACE_GREETER, "StopConflictingSession") => {
                shared.send_to_peer(peer_id, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
            }
            (IFACE_GREETER, "GetTimedLoginDetails") => {
                let mut w = Writer::default();
                w.write_bool(false);
                w.write_string("");
                w.write_u32(0);
                shared.send_to_peer(peer_id, &make_reply(shared.next_serial(), msg.serial, None, "bsi", w.buf));
            }
            (IFACE_GREETER, "StartSessionWhenReady") => {
                let mut r = Reader::new(&msg.body);
                let _service = r.read_string().unwrap_or_default();
                let should_start = r.read_bool().unwrap_or(false);
                shared.send_to_peer(peer_id, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
                let taken = {
                    let mut auth = shared.auth.lock().unwrap();
                    if should_start && auth.authenticated {
                        auth.authenticated = false;
                        auth.greetd_sock.take().map(|gs| (gs, auth.selected_session.clone()))
                    } else {
                        None
                    }
                };
                if let Some((mut gs, selected)) = taken {
                    let cmd = maybe_wrap_session_cmd(
                        shared.cfg.run_dir.as_deref(),
                        resolve_session_cmd(shared.cfg.rootfs_dir.as_deref(), &selected),
                    );
                    let gpu_env = load_runtime_gpu_env(shared.cfg.run_dir.as_deref());
                    let cmd_json: Vec<String> = cmd.iter().map(|c| json_escape(c)).collect();
                    let env_json: Vec<String> = gpu_env.iter().map(|e| json_escape(e)).collect();
                    let req = format!(
                        "{{\"type\":\"start_session\",\"cmd\":[{}],\"env\":[{}]}}",
                        cmd_json.join(","),
                        env_json.join(",")
                    );
                    match greetd_rpc(&mut gs, &req) {
                        Ok(reply) => {
                            eprintln!("gdm-shim: start_session cmd={cmd:?} env_count={} reply={reply}", gpu_env.len());
                            if json_get_string(&reply, "type").as_deref() == Some("success") {
                                if let Some(marker) = &shared.cfg.ready_file {
                                    let _ = fs::write(marker, "ok\n");
                                }
                            }
                        }
                        Err(e) => eprintln!("gdm-shim: start_session failed: {e}"),
                    }
                }
            }
            (IFACE_VERIFIER, "EnableExtensions") => {
                shared.send_to_peer(peer_id, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
            }
            (IFACE_VERIFIER, "BeginVerification") => {
                let service = Reader::new(&msg.body).read_string().unwrap_or_default();
                shared.send_to_peer(peer_id, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
                if service != "gdm-password" {
                    shared.emit_ss(peer_id, IFACE_VERIFIER, "ServiceUnavailable", &service, "Unsupported auth service");
                    continue;
                }
                {
                    let mut auth = shared.auth.lock().unwrap();
                    auth.active_service = service.clone();
                    auth.awaiting_username = true;
                }
                shared.emit_s(peer_id, IFACE_VERIFIER, "ConversationStarted", &service);
                shared.emit_ss(peer_id, IFACE_VERIFIER, "InfoQuery", &service, "Username:");
            }
            (IFACE_VERIFIER, "BeginVerificationForUser") => {
                let mut r = Reader::new(&msg.body);
                let service = r.read_string().unwrap_or_default();
                let username = r.read_string().unwrap_or_default();
                shared.send_to_peer(peer_id, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
                if service != "gdm-password" {
                    shared.emit_ss(peer_id, IFACE_VERIFIER, "ServiceUnavailable", &service, "Unsupported auth service");
                    continue;
                }
                begin_for_user(&shared, peer_id, &service, &username);
            }
            (IFACE_VERIFIER, "AnswerQuery") => {
                let mut r = Reader::new(&msg.body);
                let service = r.read_string().unwrap_or_default();
                let answer = r.read_string().unwrap_or_default();
                shared.send_to_peer(peer_id, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
                let awaiting = {
                    let mut auth = shared.auth.lock().unwrap();
                    let was = auth.awaiting_username;
                    auth.awaiting_username = false;
                    was
                };
                if awaiting {
                    begin_for_user(&shared, peer_id, &service, answer.trim());
                    continue;
                }
                eprintln!("gdm-shim: answer_query service={service} len={}", answer.len());
                let sock = shared.auth.lock().unwrap().greetd_sock.take();
                let Some(mut gs) = sock else {
                    shared.emit_s(peer_id, IFACE_VERIFIER, "ConversationStopped", &service);
                    continue;
                };
                let req = format!("{{\"type\":\"post_auth_message_response\",\"response\":{}}}", json_escape(&answer));
                match greetd_rpc(&mut gs, &req) {
                    Ok(reply) => {
                        shared.auth.lock().unwrap().greetd_sock = Some(gs);
                        handle_greetd_reply(&shared, peer_id, &service, &reply);
                    }
                    Err(e) => {
                        eprintln!("gdm-shim: answer_query failed: {e}");
                        shared.auth.lock().unwrap().close_greetd(false);
                        shared.emit_s(peer_id, IFACE_VERIFIER, "ConversationStopped", &service);
                    }
                }
            }
            (IFACE_VERIFIER, "Cancel") => {
                shared.send_to_peer(peer_id, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
                shared.auth.lock().unwrap().close_greetd(true);
                let msg = make_signal(shared.next_serial(), PATH_SESSION, IFACE_VERIFIER, "Reset", "", vec![]);
                shared.send_to_peer(peer_id, &msg);
            }
            _ => {
                shared.send_to_peer(
                    peer_id,
                    &make_error(
                        shared.next_serial(),
                        msg.serial,
                        None,
                        "org.freedesktop.DBus.Error.UnknownMethod",
                        &format!("unsupported {iface}.{member}"),
                    ),
                );
            }
        }
    }

    let remaining = {
        let mut peers = shared.peers.lock().unwrap();
        peers.retain(|p| p.id != peer_id);
        peers.len()
    };
    eprintln!("gdm-shim: peer disconnected id={peer_id} remaining={remaining}");
    // Do NOT tear down an authenticated greetd session when UserVerifier closes
    // right before Greeter calls StartSessionWhenReady on its own peer connection.
    if remaining == 0 {
        shared.auth.lock().unwrap().close_greetd(true);
    }
}

fn wait_for_reply(stream: &mut UnixStream, serial: u32) -> io::Result<DBusMessage> {
    loop {
        let msg = read_message(stream)?;
        if msg.reply_serial == Some(serial) {
            return Ok(msg);
        }
    }
}

fn run_bus_client(shared: Arc<Shared>) -> io::Result<()> {
    let mut stream = UnixStream::connect(&shared.cfg.bus_socket)?;
    let _unix_fd = sasl_client_auth(&mut stream, shared.cfg.auth_uid)?;

    let hello_serial = shared.next_serial();
    let hello = DBusMessage {
        msg_type: MSG_METHOD_CALL,
        serial: hello_serial,
        path: Some("/org/freedesktop/DBus".into()),
        interface: Some("org.freedesktop.DBus".into()),
        member: Some("Hello".into()),
        destination: Some("org.freedesktop.DBus".into()),
        ..Default::default()
    };
    send_message(&mut stream, &hello)?;
    let hello_reply = wait_for_reply(&mut stream, hello_serial)?;
    if hello_reply.msg_type == MSG_ERROR {
        return Err(io::Error::new(io::ErrorKind::Other, "DBus Hello failed"));
    }

    let switcheroo_env = load_switcheroo_gpu_env(shared.cfg.run_dir.as_deref());
    let switcheroo_name = shared.cfg.gpu_name.clone().unwrap_or_else(|| "Hardware GPU".into());
    let mut serve_switcheroo = false;

    if !shared.cfg.switcheroo_only {
        let req_serial = shared.next_serial();
        let mut bw = Writer::default();
        bw.write_string(BUS_NAME);
        bw.write_u32(3); // ALLOW_REPLACEMENT | REPLACE_EXISTING
        let req_name = DBusMessage {
            msg_type: MSG_METHOD_CALL,
            serial: req_serial,
            path: Some("/org/freedesktop/DBus".into()),
            interface: Some("org.freedesktop.DBus".into()),
            member: Some("RequestName".into()),
            destination: Some("org.freedesktop.DBus".into()),
            signature: "su".into(),
            body: bw.buf,
            ..Default::default()
        };
        send_message(&mut stream, &req_name)?;
        let name_reply = wait_for_reply(&mut stream, req_serial)?;
        if name_reply.msg_type == MSG_ERROR {
            return Err(io::Error::new(io::ErrorKind::AddrInUse, "RequestName GDM failed"));
        }
        let rc = Reader::new(&name_reply.body).read_u32().unwrap_or(0);
        if rc != 1 && rc != 4 {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("{BUS_NAME} already owned (code={rc})"),
            ));
        }
        eprintln!("gdm-shim: claimed {BUS_NAME} (peer={})", shared.cfg.peer_address);
    }

    if !switcheroo_env.is_empty() {
        let sw_serial = shared.next_serial();
        let mut sw = Writer::default();
        sw.write_string(SWITCHEROO_BUS_NAME);
        sw.write_u32(3); // ALLOW_REPLACEMENT | REPLACE_EXISTING
        let sw_req = DBusMessage {
            msg_type: MSG_METHOD_CALL,
            serial: sw_serial,
            path: Some("/org/freedesktop/DBus".into()),
            interface: Some("org.freedesktop.DBus".into()),
            member: Some("RequestName".into()),
            destination: Some("org.freedesktop.DBus".into()),
            signature: "su".into(),
            body: sw.buf,
            ..Default::default()
        };
        if send_message(&mut stream, &sw_req).is_ok() {
            if let Ok(sw_reply) = wait_for_reply(&mut stream, sw_serial) {
                let sw_rc = Reader::new(&sw_reply.body).read_u32().unwrap_or(0);
                if sw_reply.msg_type != MSG_ERROR && (sw_rc == 1 || sw_rc == 4) {
                    serve_switcheroo = true;
                    eprintln!("gdm-shim: claimed {SWITCHEROO_BUS_NAME} (gpu={switcheroo_name}, env_items={})", switcheroo_env.len() / 2);
                } else {
                    eprintln!("gdm-shim: skipped {SWITCHEROO_BUS_NAME} (rc={sw_rc})");
                }
            }
        }
    }

    if shared.cfg.switcheroo_only && !serve_switcheroo {
        eprintln!("gdm-shim: switcheroo-only exiting (Path B or bus name unavailable)");
        return Ok(());
    }

    loop {
        let msg = read_message(&mut stream)?;
        if msg.msg_type != MSG_METHOD_CALL {
            continue;
        }
        let dest = msg.sender.as_deref();
        let path = msg.path.as_deref().unwrap_or("");
        let iface = msg.interface.as_deref().unwrap_or("");
        let member = msg.member.as_deref().unwrap_or("");

        let reply = match (path, iface, member) {
            (_, IFACE_PEER, "Ping") => make_reply(shared.next_serial(), msg.serial, dest, "", vec![]),
            (PATH_SWITCHEROO, IFACE_INTROSPECT, "Introspect") if serve_switcheroo => {
                let mut w = Writer::default();
                w.write_string(XML_SWITCHEROO);
                make_reply(shared.next_serial(), msg.serial, dest, "s", w.buf)
            }
            (PATH_SWITCHEROO, IFACE_PROPS, "Get") if serve_switcheroo => {
                let mut r = Reader::new(&msg.body);
                let _pi = r.read_string().unwrap_or_default();
                let prop = r.read_string().unwrap_or_default();
                let mut w = Writer::default();
                if write_switcheroo_prop(&mut w, &prop, &switcheroo_name, &switcheroo_env) {
                    make_reply(shared.next_serial(), msg.serial, dest, "v", w.buf)
                } else {
                    make_error(
                        shared.next_serial(),
                        msg.serial,
                        dest,
                        "org.freedesktop.DBus.Error.InvalidArgs",
                        &format!("unknown property {prop}"),
                    )
                }
            }
            (PATH_SWITCHEROO, IFACE_PROPS, "GetAll") if serve_switcheroo => {
                let mut r = Reader::new(&msg.body);
                let pi = r.read_string().unwrap_or_default();
                if pi.is_empty() || pi == IFACE_SWITCHEROO {
                    let mut w = Writer::default();
                    w.write_array(8, |dict| {
                        for prop in ["HasDualGpu", "NumGPUs", "GPUs"] {
                            dict.write_dict_entry(prop, |e| {
                                let _ = write_switcheroo_prop(e, prop, &switcheroo_name, &switcheroo_env);
                            });
                        }
                    });
                    make_reply(shared.next_serial(), msg.serial, dest, "a{sv}", w.buf)
                } else {
                    make_error(
                        shared.next_serial(),
                        msg.serial,
                        dest,
                        "org.freedesktop.DBus.Error.InvalidArgs",
                        &format!("unknown interface {pi}"),
                    )
                }
            }
            (PATH_MANAGER, IFACE_INTROSPECT, "Introspect") if !shared.cfg.switcheroo_only => {
                let mut w = Writer::default();
                w.write_string(XML_MANAGER);
                make_reply(shared.next_serial(), msg.serial, dest, "s", w.buf)
            }
            (PATH_MANAGER, IFACE_PROPS, "Get") if !shared.cfg.switcheroo_only => {
                let mut r = Reader::new(&msg.body);
                let _pi = r.read_string().unwrap_or_default();
                let prop = r.read_string().unwrap_or_default();
                if prop == "Version" {
                    let mut w = Writer::default();
                    w.write_variant_string("50.3");
                    make_reply(shared.next_serial(), msg.serial, dest, "v", w.buf)
                } else {
                    make_error(
                        shared.next_serial(),
                        msg.serial,
                        dest,
                        "org.freedesktop.DBus.Error.UnknownProperty",
                        &prop,
                    )
                }
            }
            (PATH_MANAGER, IFACE_PROPS, "GetAll") if !shared.cfg.switcheroo_only => {
                let mut w = Writer::default();
                w.write_array(8, |aw| {
                    aw.write_dict_entry("Version", |dw| dw.write_variant_string("50.3"));
                });
                make_reply(shared.next_serial(), msg.serial, dest, "a{sv}", w.buf)
            }
            (PATH_MANAGER, IFACE_MANAGER, "OpenSession") if !shared.cfg.switcheroo_only => {
                eprintln!("gdm-shim: OpenSession -> {}", shared.cfg.peer_address);
                let mut w = Writer::default();
                w.write_string(&shared.cfg.peer_address);
                make_reply(shared.next_serial(), msg.serial, dest, "s", w.buf)
            }
            (PATH_MANAGER, IFACE_MANAGER, "OpenReauthenticationChannel") if !shared.cfg.switcheroo_only => {
                let u = Reader::new(&msg.body).read_string().unwrap_or_default();
                eprintln!("gdm-shim: OpenReauthenticationChannel user={u} -> {}", shared.cfg.peer_address);
                let mut w = Writer::default();
                w.write_string(&shared.cfg.peer_address);
                make_reply(shared.next_serial(), msg.serial, dest, "s", w.buf)
            }
            (PATH_MANAGER, IFACE_MANAGER, "RegisterDisplay")
            | (PATH_MANAGER, IFACE_MANAGER, "RegisterSession") if !shared.cfg.switcheroo_only => {
                make_reply(shared.next_serial(), msg.serial, dest, "", vec![])
            }
            _ => make_error(
                shared.next_serial(),
                msg.serial,
                dest,
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("unsupported {iface}.{member} on {path}"),
            ),
        };
        send_message(&mut stream, &reply)?;
    }
}

fn parse_args() -> Result<Config, String> {
    let args: Vec<String> = std::env::args().collect();
    let mut bus_socket = None;
    let mut greetd_socket = None;
    let mut run_dir = None;
    let mut rootfs_dir = None;
    let mut ready_file = None;
    let mut gpu_name = None;
    let mut auth_uid = unsafe { geteuid() };
    let mut switcheroo_only = false;

    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--bus-socket" if i + 1 < args.len() => { bus_socket = Some(args[i + 1].clone()); i += 2; }
            "--greetd-socket" if i + 1 < args.len() => { greetd_socket = Some(args[i + 1].clone()); i += 2; }
            "--run-dir" if i + 1 < args.len() => { run_dir = Some(args[i + 1].clone()); i += 2; }
            "--rootfs" if i + 1 < args.len() => { rootfs_dir = Some(args[i + 1].clone()); i += 2; }
            "--ready-file" if i + 1 < args.len() => { ready_file = Some(args[i + 1].clone()); i += 2; }
            "--gpu-name" if i + 1 < args.len() => { gpu_name = Some(args[i + 1].clone()); i += 2; }
            "--switcheroo-only" => { switcheroo_only = true; i += 1; }
            "--auth-uid" if i + 1 < args.len() => {
                auth_uid = args[i + 1].parse::<u32>().map_err(|_| "invalid --auth-uid".to_string())?;
                i += 2;
            }
            "-h" | "--help" => {
                return Err("Usage: gdm-shim --bus-socket PATH [--greetd-socket PATH] [--run-dir DIR] [--rootfs DIR] [--ready-file PATH] [--gpu-name NAME] [--switcheroo-only] [--auth-uid N]".into());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let bus_socket = bus_socket.ok_or("--bus-socket is required")?;
    let run_dir = run_dir.unwrap_or_else(|| {
        Path::new(&bus_socket)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/tmp".into())
    });
    let peer_socket = format!("{run_dir}/gdm-dbus.sock");
    let greetd_socket = greetd_socket.unwrap_or_else(|| {
        if let Some(root) = &rootfs_dir {
            format!("{root}/run/greetd.sock")
        } else {
            "/run/greetd.sock".into()
        }
    });
    let ready_file = ready_file.or_else(|| Some(format!("{run_dir}/gdm-session-ready")));

    Ok(Config {
        bus_socket,
        greetd_socket,
        peer_socket,
        peer_address: GUEST_PEER_ADDR.into(),
        run_dir: Some(run_dir),
        rootfs_dir,
        ready_file,
        gpu_name,
        auth_uid,
        switcheroo_only,
    })
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };

    let switcheroo_only = cfg.switcheroo_only;
    let listener = if switcheroo_only {
        None
    } else {
        let _ = fs::remove_file(&cfg.peer_socket);
        if let Some(rf) = &cfg.ready_file {
            let _ = fs::remove_file(rf);
        }
        let l = match UnixListener::bind(&cfg.peer_socket) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("gdm-shim: failed to bind {}: {e}", cfg.peer_socket);
                std::process::exit(1);
            }
        };
        let _ = fs::set_permissions(&cfg.peer_socket, fs::Permissions::from_mode(0o666));
        eprintln!("gdm-shim: peer D-Bus listening at {} (guest={})", cfg.peer_socket, cfg.peer_address);
        Some(l)
    };

    let default_sess = if switcheroo_only {
        String::new()
    } else {
        default_session_name(cfg.rootfs_dir.as_deref())
    };
    let shared = Arc::new(Shared {
        cfg,
        next_serial: AtomicU32::new(1),
        next_peer_id: AtomicU64::new(1),
        auth: Mutex::new(AuthState {
            selected_session: default_sess,
            selected_user: String::new(),
            greetd_sock: None,
            awaiting_username: false,
            active_service: "gdm-password".into(),
            authenticated: false,
        }),
        peers: Mutex::new(Vec::new()),
    });

    if let Some(listener) = listener {
        let peer_shared = Arc::clone(&shared);
        thread::spawn(move || {
            for conn in listener.incoming() {
                match conn {
                    Ok(stream) => {
                        let s = Arc::clone(&peer_shared);
                        thread::spawn(move || handle_peer_connection(stream, s));
                    }
                    Err(e) => {
                        eprintln!("gdm-shim: peer accept error: {e}");
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        });
    }

    if let Err(e) = run_bus_client(shared) {
        eprintln!("gdm-shim: bus client exited: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_gpu_env_and_wraps_legacy_session_script() {
        let dir = std::env::temp_dir().join(format!("dl-gdm-test-{}", std::process::id()));
        let gpu = dir.join("gpu");
        fs::create_dir_all(&gpu).unwrap();
        fs::write(
            gpu.join("gpu.env"),
            "# comment\nVK_DRIVER_FILES=/run/android-bridge/gpu/turnip_kgsl_icd.json\n\nGALLIUM_DRIVER=zink\nINVALID\n",
        )
        .unwrap();
        fs::write(gpu.join("droidlinux-session-rt"), "#!/bin/bash\n").unwrap();

        let dir_s = dir.to_str().unwrap();
        assert_eq!(
            load_runtime_gpu_env(Some(dir_s)),
            vec![
                "VK_DRIVER_FILES=/run/android-bridge/gpu/turnip_kgsl_icd.json",
                "GALLIUM_DRIVER=zink",
            ]
        );
        assert_eq!(
            maybe_wrap_session_cmd(Some(dir_s), vec!["/usr/local/bin/droidlinux-ubuntu-session".into()]),
            vec!["/bin/bash", "/run/android-bridge/gpu/droidlinux-session-rt"]
        );
        assert_eq!(
            maybe_wrap_session_cmd(Some(dir_s), vec!["/usr/bin/gnome-session".into(), "--session=ubuntu".into()]),
            vec!["/usr/bin/gnome-session", "--session=ubuntu"]
        );
        // Path B must not advertise SwitcherooControl env; Path A flattens key/value pairs.
        assert!(load_switcheroo_gpu_env(Some(dir_s)).is_empty());
        fs::write(
            gpu.join("gpu.env"),
            "DROIDLINUX_GPU_PATH=A\nVK_DRIVER_FILES=/run/android-bridge/gpu/turnip_kgsl_icd.json\nGALLIUM_DRIVER=zink\nMESA_LOADER_DRIVER_OVERRIDE=zink\nGSK_RENDERER=cairo\n",
        )
        .unwrap();
        let flat = load_switcheroo_gpu_env(Some(dir_s));
        assert_eq!(
            flat,
            vec![
                "VK_DRIVER_FILES",
                "/run/android-bridge/gpu/turnip_kgsl_icd.json",
                "GALLIUM_DRIVER",
                "zink",
                "MESA_LOADER_DRIVER_OVERRIDE",
                "zink",
            ]
        );
        let mut w = Writer::default();
        assert!(write_switcheroo_prop(&mut w, "GPUs", "Adreno (TM) 830", &flat));
        assert!(!w.buf.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
