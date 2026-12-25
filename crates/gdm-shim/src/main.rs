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
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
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
    <signal name="SessionOpened"><arg name="service_name" type="s"/></signal>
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
    rootfs_dir: Option<String>,
    ready_file: Option<String>,
    auth_uid: u32,
}

struct Shared {
    cfg: Config,
    next_serial: AtomicU32,
}

impl Shared {
    fn next_serial(&self) -> u32 {
        self.next_serial.fetch_add(1, Ordering::Relaxed)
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

struct PeerState {
    selected_session: String,
    selected_user: String,
    greetd_sock: Option<UnixStream>,
    awaiting_username: bool,
    active_service: String,
    authenticated: bool,
}

impl PeerState {
    fn close_greetd(&mut self, cancel: bool) {
        if let Some(mut s) = self.greetd_sock.take() {
            if cancel {
                let _ = greetd_rpc(&mut s, "{\"type\":\"cancel_session\"}");
            }
        }
        self.awaiting_username = false;
        self.authenticated = false;
    }

    fn emit(stream: &mut UnixStream, shared: &Shared, iface: &str, member: &str, sig: &str, body: Vec<u8>) {
        let msg = make_signal(shared.next_serial(), PATH_SESSION, iface, member, sig, body);
        if let Err(e) = send_message(stream, &msg) {
            eprintln!("gdm-shim: emit {iface}.{member} err: {e}");
        }
    }

    fn emit_s(stream: &mut UnixStream, shared: &Shared, iface: &str, member: &str, s: &str) {
        let mut w = Writer::default();
        w.write_string(s);
        Self::emit(stream, shared, iface, member, "s", w.buf);
    }

    fn emit_ss(stream: &mut UnixStream, shared: &Shared, iface: &str, member: &str, a: &str, b: &str) {
        let mut w = Writer::default();
        w.write_string(a);
        w.write_string(b);
        Self::emit(stream, shared, iface, member, "ss", w.buf);
    }

    fn handle_greetd_reply(&mut self, stream: &mut UnixStream, shared: &Shared, service: &str, reply: &str) {
        let rtype = json_get_string(reply, "type").unwrap_or_default();
        match rtype.as_str() {
            "auth_message" => {
                let mtype = json_get_string(reply, "auth_message_type").unwrap_or_else(|| "secret".into());
                let msg = json_get_string(reply, "auth_message").unwrap_or_else(|| "Password:".into());
                match mtype.as_str() {
                    "secret" => Self::emit_ss(stream, shared, IFACE_VERIFIER, "SecretInfoQuery", service, &msg),
                    "visible" => Self::emit_ss(stream, shared, IFACE_VERIFIER, "InfoQuery", service, &msg),
                    "error" => Self::emit_ss(stream, shared, IFACE_VERIFIER, "Problem", service, &msg),
                    _ => Self::emit_ss(stream, shared, IFACE_VERIFIER, "Info", service, &msg),
                }
            }
            "success" => {
                self.authenticated = true;
                Self::emit_s(stream, shared, IFACE_VERIFIER, "VerificationComplete", service);
                Self::emit_s(stream, shared, IFACE_GREETER, "SessionOpened", service);
            }
            _ => {
                let desc = json_get_string(reply, "description")
                    .unwrap_or_else(|| "Authentication failed".into());
                eprintln!("gdm-shim: auth error: {desc}");
                self.close_greetd(true);
                Self::emit_ss(
                    stream,
                    shared,
                    IFACE_VERIFIER,
                    "Problem",
                    service,
                    "Sorry, password authentication didn't work. Please try again.",
                );
                // GNOME Shell's ShellUserVerifier drives retry and unlocking via
                // ConversationStopped (it ignores VerificationFailed on UserVerifier).
                Self::emit_s(stream, shared, IFACE_VERIFIER, "ConversationStopped", service);
            }
        }
    }

    fn resolve_greetd_socket(cfg: &Config) -> String {
        if Path::new(&cfg.greetd_socket).exists() {
            return cfg.greetd_socket.clone();
        }
        if let Some(root) = &cfg.rootfs_dir {
            let run_dir = Path::new(root).join("run");
            if let Ok(entries) = fs::read_dir(&run_dir) {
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
                if let Some((_, p)) = best {
                    return p;
                }
            }
        }
        cfg.greetd_socket.clone()
    }

    fn begin_for_user(&mut self, stream: &mut UnixStream, shared: &Shared, service: &str, username: &str) {
        self.close_greetd(true);
        self.active_service = service.into();
        self.selected_user = username.into();
        eprintln!("gdm-shim: begin_for_user service={service} user={username}");
        let sock_path = Self::resolve_greetd_socket(&shared.cfg);
        let mut s = match UnixStream::connect(&sock_path) {
            Ok(sock) => sock,
            Err(e) => {
                eprintln!("gdm-shim: connect {sock_path} failed: {e}");
                Self::emit_ss(stream, shared, IFACE_VERIFIER, "ServiceUnavailable", service, &e.to_string());
                return;
            }
        };
        let req = format!("{{\"type\":\"create_session\",\"username\":{}}}", json_escape(username));
        match greetd_rpc(&mut s, &req) {
            Ok(reply) => {
                self.greetd_sock = Some(s);
                Self::emit_s(stream, shared, IFACE_VERIFIER, "ConversationStarted", service);
                self.handle_greetd_reply(stream, shared, service, &reply);
            }
            Err(e) => {
                eprintln!("gdm-shim: create_session failed: {e}");
                self.close_greetd(false);
                Self::emit_ss(stream, shared, IFACE_VERIFIER, "ServiceUnavailable", service, &e.to_string());
            }
        }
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

fn handle_peer_connection(mut stream: UnixStream, shared: Arc<Shared>) {
    if let Err(e) = sasl_peer_auth(&mut stream) {
        eprintln!("gdm-shim: peer SASL auth failed: {e}");
        return;
    }
    let default_sess = default_session_name(shared.cfg.rootfs_dir.as_deref());
    let mut state = PeerState {
        selected_session: default_sess.clone(),
        selected_user: String::new(),
        greetd_sock: None,
        awaiting_username: false,
        active_service: "gdm-password".into(),
        authenticated: false,
    };

    if !default_sess.is_empty() {
        PeerState::emit_s(&mut stream, &shared, IFACE_GREETER, "DefaultSessionNameChanged", &default_sess);
    }
    PeerState::emit_s(&mut stream, &shared, IFACE_GREETER, "DefaultLanguageNameChanged", "en_US.UTF-8");

    loop {
        let msg = match read_message(&mut stream) {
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
                let _ = send_message(&mut stream, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
            }
            (IFACE_INTROSPECT, "Introspect") => {
                let mut w = Writer::default();
                w.write_string(XML_SESSION);
                let _ = send_message(&mut stream, &make_reply(shared.next_serial(), msg.serial, None, "s", w.buf));
            }
            (IFACE_GREETER, "SelectSession") => {
                if let Ok(name) = Reader::new(&msg.body).read_string() {
                    if !name.is_empty() {
                        state.selected_session = name;
                    }
                    eprintln!("gdm-shim: selected session: {}", state.selected_session);
                }
                let _ = send_message(&mut stream, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
            }
            (IFACE_GREETER, "SelectUser") => {
                if let Ok(u) = Reader::new(&msg.body).read_string() {
                    state.selected_user = u;
                }
                let _ = send_message(&mut stream, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
            }
            (IFACE_GREETER, "BeginAutoLogin") | (IFACE_GREETER, "StopConflictingSession") => {
                let _ = send_message(&mut stream, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
            }
            (IFACE_GREETER, "GetTimedLoginDetails") => {
                let mut w = Writer::default();
                w.write_bool(false);
                w.write_string("");
                w.write_u32(0);
                let _ = send_message(&mut stream, &make_reply(shared.next_serial(), msg.serial, None, "bsi", w.buf));
            }
            (IFACE_GREETER, "StartSessionWhenReady") => {
                let mut r = Reader::new(&msg.body);
                let _service = r.read_string().unwrap_or_default();
                let should_start = r.read_bool().unwrap_or(false);
                let _ = send_message(&mut stream, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
                if should_start && state.authenticated {
                    if let Some(mut gs) = state.greetd_sock.take() {
                        let cmd = resolve_session_cmd(shared.cfg.rootfs_dir.as_deref(), &state.selected_session);
                        let cmd_json: Vec<String> = cmd.iter().map(|c| json_escape(c)).collect();
                        let req = format!("{{\"type\":\"start_session\",\"cmd\":[{}],\"env\":[]}}", cmd_json.join(","));
                        match greetd_rpc(&mut gs, &req) {
                            Ok(reply) => {
                                eprintln!("gdm-shim: start_session cmd={cmd:?} reply={reply}");
                                if json_get_string(&reply, "type").as_deref() == Some("success") {
                                    if let Some(marker) = &shared.cfg.ready_file {
                                        let _ = fs::write(marker, "ok\n");
                                    }
                                }
                            }
                            Err(e) => eprintln!("gdm-shim: start_session failed: {e}"),
                        }
                    }
                    state.authenticated = false;
                }
            }
            (IFACE_VERIFIER, "EnableExtensions") => {
                let _ = send_message(&mut stream, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
            }
            (IFACE_VERIFIER, "BeginVerification") => {
                let service = Reader::new(&msg.body).read_string().unwrap_or_default();
                let _ = send_message(&mut stream, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
                if service != "gdm-password" {
                    PeerState::emit_ss(&mut stream, &shared, IFACE_VERIFIER, "ServiceUnavailable", &service, "Unsupported auth service");
                    continue;
                }
                state.active_service = service.clone();
                state.awaiting_username = true;
                PeerState::emit_s(&mut stream, &shared, IFACE_VERIFIER, "ConversationStarted", &service);
                PeerState::emit_ss(&mut stream, &shared, IFACE_VERIFIER, "InfoQuery", &service, "Username:");
            }
            (IFACE_VERIFIER, "BeginVerificationForUser") => {
                let mut r = Reader::new(&msg.body);
                let service = r.read_string().unwrap_or_default();
                let username = r.read_string().unwrap_or_default();
                let _ = send_message(&mut stream, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
                if service != "gdm-password" {
                    PeerState::emit_ss(&mut stream, &shared, IFACE_VERIFIER, "ServiceUnavailable", &service, "Unsupported auth service");
                    continue;
                }
                state.begin_for_user(&mut stream, &shared, &service, &username);
            }
            (IFACE_VERIFIER, "AnswerQuery") => {
                let mut r = Reader::new(&msg.body);
                let service = r.read_string().unwrap_or_default();
                let answer = r.read_string().unwrap_or_default();
                let _ = send_message(&mut stream, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
                if state.awaiting_username {
                    state.awaiting_username = false;
                    state.begin_for_user(&mut stream, &shared, &service, answer.trim());
                    continue;
                }
                eprintln!("gdm-shim: answer_query service={service} len={}", answer.len());
                let Some(mut gs) = state.greetd_sock.take() else {
                    PeerState::emit_s(&mut stream, &shared, IFACE_VERIFIER, "ConversationStopped", &service);
                    continue;
                };
                let req = format!("{{\"type\":\"post_auth_message_response\",\"response\":{}}}", json_escape(&answer));
                match greetd_rpc(&mut gs, &req) {
                    Ok(reply) => {
                        state.greetd_sock = Some(gs);
                        state.handle_greetd_reply(&mut stream, &shared, &service, &reply);
                    }
                    Err(e) => {
                        eprintln!("gdm-shim: answer_query failed: {e}");
                        state.close_greetd(false);
                        PeerState::emit_s(&mut stream, &shared, IFACE_VERIFIER, "ConversationStopped", &service);
                    }
                }
            }
            (IFACE_VERIFIER, "Cancel") => {
                let _ = send_message(&mut stream, &make_reply(shared.next_serial(), msg.serial, None, "", vec![]));
                state.close_greetd(true);
                PeerState::emit(&mut stream, &shared, IFACE_VERIFIER, "Reset", "", vec![]);
            }
            _ => {
                let _ = send_message(
                    &mut stream,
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
    state.close_greetd(true);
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
            (PATH_MANAGER, IFACE_INTROSPECT, "Introspect") => {
                let mut w = Writer::default();
                w.write_string(XML_MANAGER);
                make_reply(shared.next_serial(), msg.serial, dest, "s", w.buf)
            }
            (PATH_MANAGER, IFACE_PROPS, "Get") => {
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
            (PATH_MANAGER, IFACE_PROPS, "GetAll") => {
                let mut w = Writer::default();
                w.write_array(8, |aw| {
                    aw.write_dict_entry("Version", |dw| dw.write_variant_string("50.3"));
                });
                make_reply(shared.next_serial(), msg.serial, dest, "a{sv}", w.buf)
            }
            (PATH_MANAGER, IFACE_MANAGER, "OpenSession")
            | (PATH_MANAGER, IFACE_MANAGER, "OpenReauthenticationChannel") => {
                let mut w = Writer::default();
                w.write_string(&shared.cfg.peer_address);
                make_reply(shared.next_serial(), msg.serial, dest, "s", w.buf)
            }
            (PATH_MANAGER, IFACE_MANAGER, "RegisterDisplay")
            | (PATH_MANAGER, IFACE_MANAGER, "RegisterSession") => {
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
    let mut auth_uid = unsafe { geteuid() };

    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--bus-socket" if i + 1 < args.len() => { bus_socket = Some(args[i + 1].clone()); i += 2; }
            "--greetd-socket" if i + 1 < args.len() => { greetd_socket = Some(args[i + 1].clone()); i += 2; }
            "--run-dir" if i + 1 < args.len() => { run_dir = Some(args[i + 1].clone()); i += 2; }
            "--rootfs" if i + 1 < args.len() => { rootfs_dir = Some(args[i + 1].clone()); i += 2; }
            "--ready-file" if i + 1 < args.len() => { ready_file = Some(args[i + 1].clone()); i += 2; }
            "--auth-uid" if i + 1 < args.len() => {
                auth_uid = args[i + 1].parse::<u32>().map_err(|_| "invalid --auth-uid".to_string())?;
                i += 2;
            }
            "-h" | "--help" => {
                return Err("Usage: gdm-shim --bus-socket PATH [--greetd-socket PATH] [--run-dir DIR] [--rootfs DIR] [--ready-file PATH] [--auth-uid N]".into());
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
        rootfs_dir,
        ready_file,
        auth_uid,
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

    let _ = fs::remove_file(&cfg.peer_socket);
    if let Some(rf) = &cfg.ready_file {
        let _ = fs::remove_file(rf);
    }
    let listener = match UnixListener::bind(&cfg.peer_socket) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("gdm-shim: failed to bind {}: {e}", cfg.peer_socket);
            std::process::exit(1);
        }
    };
    let _ = fs::set_permissions(&cfg.peer_socket, fs::Permissions::from_mode(0o666));
    eprintln!("gdm-shim: peer D-Bus listening at {} (guest={})", cfg.peer_socket, cfg.peer_address);

    let shared = Arc::new(Shared {
        cfg,
        next_serial: AtomicU32::new(1),
    });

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

    if let Err(e) = run_bus_client(shared) {
        eprintln!("gdm-shim: bus client exited: {e}");
        std::process::exit(1);
    }
}
