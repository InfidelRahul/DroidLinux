//! DroidLinux `logind-shim`: minimal multi-user `org.freedesktop.login1` D-Bus service
//! allowing Linux display managers (`greetd`, etc.) and Wayland desktops to run without `systemd`.

mod dbus_wire;
mod systemd_scope;

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use dbus_wire::{
    read_message, sasl_client_auth, sasl_server_auth, send_message, DBusMessage, Reader, Writer,
    MSG_ERROR, MSG_METHOD_CALL, MSG_METHOD_RETURN, MSG_SIGNAL,
};

extern "C" {
    fn geteuid() -> u32;
    fn pipe2(fds: *mut i32, flags: i32) -> i32;
    fn close(fd: i32) -> i32;
}

const O_CLOEXEC: i32 = 0x80000;

const BUS_NAME: &str = "org.freedesktop.login1";
const PATH_MANAGER: &str = "/org/freedesktop/login1";
const PATH_SEAT: &str = "/org/freedesktop/login1/seat/seat0";
const SESSION_PREFIX: &str = "/org/freedesktop/login1/session/";
const USER_PREFIX: &str = "/org/freedesktop/login1/user/_";

const IFACE_MANAGER: &str = "org.freedesktop.login1.Manager";
const IFACE_SESSION: &str = "org.freedesktop.login1.Session";
const IFACE_SEAT: &str = "org.freedesktop.login1.Seat";
const IFACE_USER: &str = "org.freedesktop.login1.User";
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
    <method name="Set"><arg name="interface" type="s" direction="in"/><arg name="property" type="s" direction="in"/><arg name="value" type="v" direction="in"/></method>
  </interface>
  <interface name="org.freedesktop.login1.Manager">
    <method name="CreateSession">
      <arg name="uid" type="u" direction="in"/>
      <arg name="pid" type="u" direction="in"/>
      <arg name="service" type="s" direction="in"/>
      <arg name="type" type="s" direction="in"/>
      <arg name="class" type="s" direction="in"/>
      <arg name="desktop" type="s" direction="in"/>
      <arg name="seat_id" type="s" direction="in"/>
      <arg name="vtnr" type="u" direction="in"/>
      <arg name="tty" type="s" direction="in"/>
      <arg name="display" type="s" direction="in"/>
      <arg name="remote" type="b" direction="in"/>
      <arg name="remote_user" type="s" direction="in"/>
      <arg name="remote_host" type="s" direction="in"/>
      <arg name="properties" type="a(sv)" direction="in"/>
      <arg name="session_id" type="s" direction="out"/>
      <arg name="object_path" type="o" direction="out"/>
      <arg name="runtime_path" type="s" direction="out"/>
      <arg name="fifo_fd" type="h" direction="out"/>
      <arg name="uid_out" type="u" direction="out"/>
      <arg name="seat_out" type="s" direction="out"/>
      <arg name="vtnr_out" type="u" direction="out"/>
      <arg name="existing" type="b" direction="out"/>
    </method>
    <method name="ReleaseSession"><arg name="session_id" type="s" direction="in"/></method>
    <method name="GetSession"><arg name="session_id" type="s" direction="in"/><arg name="object_path" type="o" direction="out"/></method>
    <method name="GetSessionByPID"><arg name="pid" type="u" direction="in"/><arg name="object_path" type="o" direction="out"/></method>
    <method name="GetUser"><arg name="uid" type="u" direction="in"/><arg name="object_path" type="o" direction="out"/></method>
    <method name="ListSessions"><arg name="sessions" type="a(susso)" direction="out"/></method>
    <method name="ListUsers"><arg name="users" type="a(uso)" direction="out"/></method>
    <method name="CanPowerOff"><arg name="result" type="s" direction="out"/></method>
    <method name="CanReboot"><arg name="result" type="s" direction="out"/></method>
    <method name="CanSuspend"><arg name="result" type="s" direction="out"/></method>
    <method name="CanHibernate"><arg name="result" type="s" direction="out"/></method>
    <method name="PowerOff"><arg name="interactive" type="b" direction="in"/></method>
    <method name="Reboot"><arg name="interactive" type="b" direction="in"/></method>
    <method name="Suspend"><arg name="interactive" type="b" direction="in"/></method>
    <method name="LockSession"><arg name="session_id" type="s" direction="in"/></method>
    <method name="UnlockSession"><arg name="session_id" type="s" direction="in"/></method>
    <method name="LockSessions"/>
    <method name="UnlockSessions"/>
    <signal name="SessionNew"><arg name="session_id" type="s"/><arg name="object_path" type="o"/></signal>
    <signal name="SessionRemoved"><arg name="session_id" type="s"/><arg name="object_path" type="o"/></signal>
    <signal name="UserNew"><arg name="uid" type="u"/><arg name="object_path" type="o"/></signal>
    <signal name="UserRemoved"><arg name="uid" type="u"/><arg name="object_path" type="o"/></signal>
  </interface>
  <node name="session"/>
  <node name="seat"/>
  <node name="user"/>
</node>"#;

const XML_SESSION: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.login1.Session">
    <method name="Lock"/>
    <method name="Unlock"/>
    <method name="Activate"/>
    <method name="Terminate"/>
    <method name="SetLockedHint"><arg name="locked" type="b" direction="in"/></method>
    <property name="Id" type="s" access="read"/>
    <property name="Name" type="s" access="read"/>
    <property name="Type" type="s" access="read"/>
    <property name="Class" type="s" access="read"/>
    <property name="State" type="s" access="read"/>
    <property name="Active" type="b" access="read"/>
    <property name="Remote" type="b" access="read"/>
    <property name="LockedHint" type="b" access="read"/>
    <property name="Seat" type="(so)" access="read"/>
    <property name="User" type="(uo)" access="read"/>
    <property name="Desktop" type="s" access="read"/>
    <property name="VTNr" type="u" access="read"/>
  </interface>
</node>"#;

const XML_SEAT: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.login1.Seat">
    <property name="Id" type="s" access="read"/>
    <property name="CanGraphical" type="b" access="read"/>
    <property name="CanTTY" type="b" access="read"/>
    <property name="CanMultiSession" type="b" access="read"/>
    <property name="ActiveSession" type="(so)" access="read"/>
  </interface>
</node>"#;

const XML_USER: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.login1.User">
    <property name="UID" type="u" access="read"/>
    <property name="Name" type="s" access="read"/>
    <property name="RuntimePath" type="s" access="read"/>
    <property name="State" type="s" access="read"/>
    <property name="Display" type="(so)" access="read"/>
  </interface>
</node>"#;

#[derive(Clone)]
struct SessionInfo {
    id: String,
    uid: u32,
    pid: u32,
    user: String,
    session_type: String,
    class: String,
    desktop: String,
    seat: String,
    vtnr: u32,
    remote: bool,
    locked: bool,
    active: bool,
    runtime_path: String,
    fifo_write_fd: Option<i32>,
}

impl SessionInfo {
    fn object_path(&self) -> String {
        format!("{SESSION_PREFIX}{}", self.id)
    }

    fn user_path(&self) -> String {
        format!("{USER_PREFIX}{}", self.uid)
    }
}

struct DispatchResult {
    reply: Option<DBusMessage>,
    signals: Vec<DBusMessage>,
    /// File descriptors to close in `logind-shim` *after* `reply` has been transmitted via `sendmsg`.
    close_after_send: Vec<i32>,
}

struct LoginState {
    default_uid: u32,
    auth_uid: Option<u32>,
    default_user: String,
    run_dir: Option<String>,
    rootfs_dir: Option<String>,
    unix_fd_negotiated: AtomicBool,
    next_serial: AtomicU32,
    next_session_num: AtomicU32,
    shutdown_file: Option<String>,
    fallback_locked: AtomicBool,
    sessions: Mutex<Vec<SessionInfo>>,
    scope_uids: Mutex<Vec<u32>>,
}

impl LoginState {
    fn next_serial(&self) -> u32 {
        self.next_serial.fetch_add(1, Ordering::Relaxed)
    }

    fn record_action(&self, action: &str) {
        if let Some(path) = &self.shutdown_file {
            let _ = fs::write(path, format!("{action}\n"));
        }
        eprintln!("logind-shim: power action requested: {action}");
    }

    fn fallback_session(&self) -> SessionInfo {
        SessionInfo {
            id: "c1".into(),
            uid: self.default_uid,
            pid: 0,
            user: self.default_user.clone(),
            session_type: "wayland".into(),
            class: "user".into(),
            desktop: String::new(),
            seat: "seat0".into(),
            vtnr: 0,
            remote: false,
            locked: self.fallback_locked.load(Ordering::Acquire),
            active: true,
            runtime_path: format!("/run/user/{}", self.default_uid),
            fifo_write_fd: None,
        }
    }

    fn active_session(&self) -> SessionInfo {
        let list = self.sessions.lock().unwrap();
        if let Some(s) = list.iter().rev().find(|s| s.active && s.class == "user") {
            return s.clone();
        }
        if let Some(s) = list.iter().rev().find(|s| s.active) {
            return s.clone();
        }
        if let Some(s) = list.last() {
            return s.clone();
        }
        self.fallback_session()
    }

    fn find_session_by_id(&self, id: &str) -> Option<SessionInfo> {
        let list = self.sessions.lock().unwrap();
        if list.is_empty() {
            return (id == "c1").then(|| self.fallback_session());
        }
        list.iter().find(|s| s.id == id).cloned()
    }

    fn find_session_by_pid(&self, pid: u32) -> SessionInfo {
        let list = self.sessions.lock().unwrap();
        if pid != 0 {
            if let Some(s) = list.iter().find(|s| s.pid == pid) {
                return s.clone();
            }
        }
        if let Some(s) = list.iter().rev().find(|s| s.active && s.class == "user") {
            return s.clone();
        }
        if let Some(s) = list.last() {
            return s.clone();
        }
        self.fallback_session()
    }

    fn all_sessions(&self) -> Vec<SessionInfo> {
        let list = self.sessions.lock().unwrap();
        if list.is_empty() {
            vec![self.fallback_session()]
        } else {
            list.clone()
        }
    }

    fn all_users(&self) -> Vec<(u32, String, String)> {
        let sessions = self.all_sessions();
        let mut users: Vec<(u32, String, String)> = Vec::new();
        for s in sessions {
            if !users.iter().any(|(u, _, _)| *u == s.uid) {
                users.push((s.uid, s.user.clone(), s.user_path()));
            }
        }
        users
    }

    fn resolve_username(&self, uid: u32) -> String {
        let mut candidates = Vec::new();
        if let Some(ref rf) = self.rootfs_dir {
            candidates.push(format!("{rf}/etc/passwd"));
        }
        candidates.push("/etc/passwd".to_string());
        for path in candidates {
            if let Ok(content) = fs::read_to_string(path) {
                for line in content.lines() {
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    let mut parts = line.split(':');
                    let name = parts.next();
                    let _pw = parts.next();
                    let puid = parts.next().and_then(|s| s.parse::<u32>().ok());
                    if let (Some(n), Some(u)) = (name, puid) {
                        if u == uid {
                            return n.to_string();
                        }
                    }
                }
            }
        }
        if uid == self.default_uid {
            return self.default_user.clone();
        }
        format!("uid-{uid}")
    }

    fn ensure_runtime_dir(&self, uid: u32) {
        if let Some(ref rd) = self.run_dir {
            let p = format!("{rd}/user-{uid}");
            let _ = fs::create_dir_all(&p);
            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o700));
            let mut started = self.scope_uids.lock().unwrap();
            if !started.contains(&uid) {
                started.push(uid);
                systemd_scope::spawn_user_scope_listener(rd, uid);
            }
        }
    }

    fn build_signal(&self, member: &str, sig: &str, body: Vec<u8>) -> DBusMessage {
        DBusMessage {
            msg_type: MSG_SIGNAL,
            flags: 0,
            serial: self.next_serial(),
            path: Some(PATH_MANAGER.to_string()),
            interface: Some(IFACE_MANAGER.to_string()),
            member: Some(member.to_string()),
            signature: sig.to_string(),
            body,
            ..Default::default()
        }
    }
}

fn reply_ok(
    state: &LoginState,
    req: &DBusMessage,
    sig: &str,
    body: Vec<u8>,
    fds: Vec<i32>,
) -> DBusMessage {
    DBusMessage {
        msg_type: MSG_METHOD_RETURN,
        flags: 0,
        serial: state.next_serial(),
        reply_serial: Some(req.serial),
        destination: req.sender.clone(),
        signature: sig.to_string(),
        body,
        fds,
        ..Default::default()
    }
}

fn reply_err(state: &LoginState, req: &DBusMessage, err_name: &str, msg: &str) -> DBusMessage {
    let mut w = Writer::default();
    w.write_string(msg);
    DBusMessage {
        msg_type: MSG_ERROR,
        flags: 0,
        serial: state.next_serial(),
        error_name: Some(err_name.to_string()),
        reply_serial: Some(req.serial),
        destination: req.sender.clone(),
        signature: "s".to_string(),
        body: w.buf,
        ..Default::default()
    }
}

fn handle_properties_get(state: &LoginState, req: &DBusMessage, path: &str) -> DBusMessage {
    let mut r = Reader::new(&req.body);
    let iface = match r.read_string() {
        Ok(s) => s,
        Err(_) => {
            return reply_err(
                state,
                req,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "bad interface",
            )
        }
    };
    let prop = match r.read_string() {
        Ok(s) => s,
        Err(_) => {
            return reply_err(
                state,
                req,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "bad property",
            )
        }
    };

    let mut w = Writer::default();
    if let Some(id) = path.strip_prefix(SESSION_PREFIX) {
        if iface == IFACE_SESSION {
            if let Some(s) = state.find_session_by_id(id) {
                match prop.as_str() {
                    "Id" => w.write_variant_string(&s.id),
                    "Name" => w.write_variant_string(&s.user),
                    "Type" => w.write_variant_string(&s.session_type),
                    "Class" => w.write_variant_string(&s.class),
                    "State" => w.write_variant_string(if s.active { "active" } else { "online" }),
                    "Active" => w.write_variant_bool(s.active),
                    "Remote" => w.write_variant_bool(s.remote),
                    "LockedHint" => w.write_variant_bool(s.locked),
                    "Seat" => w.write_variant_so(&s.seat, PATH_SEAT),
                    "User" => w.write_variant_uo(s.uid, &s.user_path()),
                    "Desktop" => w.write_variant_string(&s.desktop),
                    "VTNr" => {
                        w.write_signature("u");
                        w.write_u32(s.vtnr);
                    }
                    _ => {
                        return reply_err(
                            state,
                            req,
                            "org.freedesktop.DBus.Error.UnknownProperty",
                            &format!("unknown property {iface}.{prop} on {path}"),
                        );
                    }
                }
                return reply_ok(state, req, "v", w.buf, Vec::new());
            }
        }
    }

    if let Some(uid_str) = path.strip_prefix(USER_PREFIX) {
        if iface == IFACE_USER {
            if let Ok(uid) = uid_str.parse::<u32>() {
                let user_name = state.resolve_username(uid);
                let sessions = state.all_sessions();
                let display = sessions
                    .iter()
                    .rev()
                    .find(|s| s.uid == uid)
                    .cloned()
                    .unwrap_or_else(|| state.active_session());
                match prop.as_str() {
                    "UID" => {
                        w.write_signature("u");
                        w.write_u32(uid);
                    }
                    "Name" => w.write_variant_string(&user_name),
                    "RuntimePath" => w.write_variant_string(&display.runtime_path),
                    "State" => w.write_variant_string("active"),
                    "Display" => w.write_variant_so(&display.id, &display.object_path()),
                    _ => {
                        return reply_err(
                            state,
                            req,
                            "org.freedesktop.DBus.Error.UnknownProperty",
                            &format!("unknown property {iface}.{prop} on {path}"),
                        );
                    }
                }
                return reply_ok(state, req, "v", w.buf, Vec::new());
            }
        }
    }

    match (path, iface.as_str(), prop.as_str()) {
        (PATH_SEAT, IFACE_SEAT, "Id") => w.write_variant_string("seat0"),
        (PATH_SEAT, IFACE_SEAT, "CanGraphical") => w.write_variant_bool(true),
        (PATH_SEAT, IFACE_SEAT, "CanTTY") => w.write_variant_bool(false),
        (PATH_SEAT, IFACE_SEAT, "CanMultiSession") => w.write_variant_bool(true),
        (PATH_SEAT, IFACE_SEAT, "ActiveSession") => {
            let active = state.active_session();
            w.write_variant_so(&active.id, &active.object_path());
        }
        (PATH_MANAGER, IFACE_MANAGER, "Docked")
        | (PATH_MANAGER, IFACE_MANAGER, "LidClosed")
        | (PATH_MANAGER, IFACE_MANAGER, "PreparingForShutdown")
        | (PATH_MANAGER, IFACE_MANAGER, "PreparingForSleep") => w.write_variant_bool(false),
        _ => {
            return reply_err(
                state,
                req,
                "org.freedesktop.DBus.Error.UnknownProperty",
                &format!("unknown property {iface}.{prop} on {path}"),
            );
        }
    }
    reply_ok(state, req, "v", w.buf, Vec::new())
}

fn handle_properties_get_all(state: &LoginState, req: &DBusMessage, path: &str) -> DBusMessage {
    let mut r = Reader::new(&req.body);
    let iface = r.read_string().unwrap_or_default();
    let mut w = Writer::default();
    w.write_array(8, |aw| {
        if let Some(id) = path.strip_prefix(SESSION_PREFIX) {
            if iface == IFACE_SESSION {
                if let Some(s) = state.find_session_by_id(id) {
                    aw.write_dict_entry("Id", |v| v.write_variant_string(&s.id));
                    aw.write_dict_entry("Name", |v| v.write_variant_string(&s.user));
                    aw.write_dict_entry("Type", |v| v.write_variant_string(&s.session_type));
                    aw.write_dict_entry("Class", |v| v.write_variant_string(&s.class));
                    aw.write_dict_entry("State", |v| {
                        v.write_variant_string(if s.active { "active" } else { "online" })
                    });
                    aw.write_dict_entry("Active", |v| v.write_variant_bool(s.active));
                    aw.write_dict_entry("Remote", |v| v.write_variant_bool(s.remote));
                    aw.write_dict_entry("LockedHint", |v| v.write_variant_bool(s.locked));
                    aw.write_dict_entry("Seat", |v| v.write_variant_so(&s.seat, PATH_SEAT));
                    aw.write_dict_entry("User", |v| v.write_variant_uo(s.uid, &s.user_path()));
                    aw.write_dict_entry("Desktop", |v| v.write_variant_string(&s.desktop));
                    aw.write_dict_entry("VTNr", |v| {
                        v.write_signature("u");
                        v.write_u32(s.vtnr);
                    });
                }
                return;
            }
        }
        if let Some(uid_str) = path.strip_prefix(USER_PREFIX) {
            if iface == IFACE_USER {
                if let Ok(uid) = uid_str.parse::<u32>() {
                    let user_name = state.resolve_username(uid);
                    let sessions = state.all_sessions();
                    let display = sessions
                        .iter()
                        .rev()
                        .find(|s| s.uid == uid)
                        .cloned()
                        .unwrap_or_else(|| state.active_session());
                    aw.write_dict_entry("UID", |v| {
                        v.write_signature("u");
                        v.write_u32(uid);
                    });
                    aw.write_dict_entry("Name", |v| v.write_variant_string(&user_name));
                    aw.write_dict_entry("RuntimePath", |v| {
                        v.write_variant_string(&display.runtime_path)
                    });
                    aw.write_dict_entry("State", |v| v.write_variant_string("active"));
                    aw.write_dict_entry("Display", |v| {
                        v.write_variant_so(&display.id, &display.object_path())
                    });
                }
                return;
            }
        }
        match (path, iface.as_str()) {
            (PATH_SEAT, IFACE_SEAT) => {
                let active = state.active_session();
                aw.write_dict_entry("Id", |v| v.write_variant_string("seat0"));
                aw.write_dict_entry("CanGraphical", |v| v.write_variant_bool(true));
                aw.write_dict_entry("CanTTY", |v| v.write_variant_bool(false));
                aw.write_dict_entry("CanMultiSession", |v| v.write_variant_bool(true));
                aw.write_dict_entry("ActiveSession", |v| {
                    v.write_variant_so(&active.id, &active.object_path())
                });
            }
            (PATH_MANAGER, IFACE_MANAGER) => {
                aw.write_dict_entry("Docked", |v| v.write_variant_bool(false));
                aw.write_dict_entry("LidClosed", |v| v.write_variant_bool(false));
                aw.write_dict_entry("PreparingForShutdown", |v| v.write_variant_bool(false));
                aw.write_dict_entry("PreparingForSleep", |v| v.write_variant_bool(false));
            }
            _ => {}
        }
    });
    reply_ok(state, req, "a{sv}", w.buf, Vec::new())
}

fn handle_create_session(
    state: &LoginState,
    req: &DBusMessage,
    unix_fd_negotiated: bool,
) -> DispatchResult {
    let mut r = Reader::new(&req.body);
    let parsed = (|| -> io::Result<(u32, u32, String, String, String, String, u32, bool)> {
        let uid = r.read_u32()?;
        let pid = r.read_u32()?;
        let _service = r.read_string()?;
        let session_type = r.read_string()?;
        let class = r.read_string()?;
        let desktop = r.read_string()?;
        let seat = r.read_string()?;
        let vtnr = r.read_u32()?;
        let _tty = r.read_string()?;
        let _display = r.read_string()?;
        let remote = r.read_bool()?;
        let _remote_user = r.read_string()?;
        let _remote_host = r.read_string()?;
        Ok((uid, pid, session_type, class, desktop, seat, vtnr, remote))
    })();

    let (uid, pid, session_type, class, desktop, raw_seat, vtnr, remote) = match parsed {
        Ok(v) => v,
        Err(e) => {
            return DispatchResult {
                reply: Some(reply_err(
                    state,
                    req,
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    &format!("invalid CreateSession args: {e}"),
                )),
                signals: Vec::new(),
                close_after_send: Vec::new(),
            };
        }
    };

    if !unix_fd_negotiated {
        return DispatchResult {
            reply: Some(reply_err(
                state,
                req,
                "org.freedesktop.DBus.Error.NotSupported",
                "bus connection did not negotiate Unix FD passing",
            )),
            signals: Vec::new(),
            close_after_send: Vec::new(),
        };
    }

    let mut pipe_fds = [-1i32; 2];
    if unsafe { pipe2(pipe_fds.as_mut_ptr(), O_CLOEXEC) } != 0 {
        return DispatchResult {
            reply: Some(reply_err(
                state,
                req,
                "org.freedesktop.DBus.Error.Failed",
                "pipe2 failed creating session FIFO",
            )),
            signals: Vec::new(),
            close_after_send: Vec::new(),
        };
    }
    let read_fd = pipe_fds[0];
    let write_fd = pipe_fds[1];

    let num = state.next_session_num.fetch_add(1, Ordering::Relaxed);
    let id = format!("c{num}");
    let seat = if raw_seat.is_empty() {
        "seat0".to_string()
    } else {
        raw_seat
    };
    let user = state.resolve_username(uid);
    let runtime_path = format!("/run/user/{uid}");
    state.ensure_runtime_dir(uid);

    let info = SessionInfo {
        id: id.clone(),
        uid,
        pid,
        user: user.clone(),
        session_type: if session_type.is_empty() {
            "wayland".to_string()
        } else {
            session_type
        },
        class: if class.is_empty() {
            "user".to_string()
        } else {
            class
        },
        desktop,
        seat: seat.clone(),
        vtnr,
        remote,
        locked: false,
        active: true,
        runtime_path: runtime_path.clone(),
        fifo_write_fd: Some(write_fd),
    };
    let obj_path = info.object_path();
    let user_path = info.user_path();

    let is_new_user = {
        let mut list = state.sessions.lock().unwrap();
        let existed = list.iter().any(|s| s.uid == uid);
        list.push(info);
        !existed
    };

    eprintln!("logind-shim: created session {id} (uid={uid}, user={user}, pid={pid})");

    let mut signals = Vec::new();
    if is_new_user {
        let mut uw = Writer::default();
        uw.write_u32(uid);
        uw.write_object_path(&user_path);
        signals.push(state.build_signal("UserNew", "uo", uw.buf));
    }
    let mut sw = Writer::default();
    sw.write_string(&id);
    sw.write_object_path(&obj_path);
    signals.push(state.build_signal("SessionNew", "so", sw.buf));

    let mut w = Writer::default();
    w.write_string(&id);
    w.write_object_path(&obj_path);
    w.write_string(&runtime_path);
    w.write_u32(0); // fd index 0 into msg.fds
    w.write_u32(uid);
    w.write_string(&seat);
    w.write_u32(vtnr);
    w.write_bool(false); // existing

    DispatchResult {
        reply: Some(reply_ok(state, req, "soshusub", w.buf, vec![read_fd])),
        signals,
        close_after_send: vec![read_fd],
    }
}

fn handle_release_session(state: &LoginState, req: &DBusMessage) -> DispatchResult {
    let mut r = Reader::new(&req.body);
    let id = r.read_string().unwrap_or_default();
    let mut signals = Vec::new();

    let removed = {
        let mut list = state.sessions.lock().unwrap();
        if let Some(pos) = list.iter().position(|s| s.id == id) {
            let s = list.remove(pos);
            let user_empty = !list.iter().any(|o| o.uid == s.uid);
            Some((s, user_empty))
        } else {
            None
        }
    };

    if let Some((s, user_empty)) = removed {
        if let Some(fd) = s.fifo_write_fd {
            unsafe {
                close(fd);
            }
        }
        eprintln!("logind-shim: released session {} (uid={})", s.id, s.uid);
        let mut sw = Writer::default();
        sw.write_string(&s.id);
        sw.write_object_path(&s.object_path());
        signals.push(state.build_signal("SessionRemoved", "so", sw.buf));
        if user_empty {
            let mut uw = Writer::default();
            uw.write_u32(s.uid);
            uw.write_object_path(&s.user_path());
            signals.push(state.build_signal("UserRemoved", "uo", uw.buf));
        }
    }

    DispatchResult {
        reply: Some(reply_ok(state, req, "", Vec::new(), Vec::new())),
        signals,
        close_after_send: Vec::new(),
    }
}

fn set_session_locked(state: &LoginState, id: Option<&str>, locked: bool) {
    let mut list = state.sessions.lock().unwrap();
    if list.is_empty() {
        if id.is_none() || id == Some("c1") {
            state.fallback_locked.store(locked, Ordering::Release);
        }
        return;
    }
    for s in list.iter_mut() {
        if id.is_none() || id == Some(s.id.as_str()) {
            s.locked = locked;
        }
    }
}

fn dispatch(state: &LoginState, req: &DBusMessage) -> DispatchResult {
    dispatch_with_unix_fd(
        state,
        req,
        state.unix_fd_negotiated.load(Ordering::Relaxed),
    )
}

fn dispatch_with_unix_fd(
    state: &LoginState,
    req: &DBusMessage,
    unix_fd_negotiated: bool,
) -> DispatchResult {
    let empty = DispatchResult {
        reply: None,
        signals: Vec::new(),
        close_after_send: Vec::new(),
    };
    if req.msg_type != MSG_METHOD_CALL {
        return empty;
    }
    let path = req.path.as_deref().unwrap_or("");
    let iface = req.interface.as_deref().unwrap_or("");
    let member = req.member.as_deref().unwrap_or("");

    let simple = |reply: DBusMessage| DispatchResult {
        reply: Some(reply),
        signals: Vec::new(),
        close_after_send: Vec::new(),
    };

    if iface == IFACE_PEER && member == "Ping" {
        return simple(reply_ok(state, req, "", Vec::new(), Vec::new()));
    }
    if iface == IFACE_INTROSPECT && member == "Introspect" {
        let xml = if path.starts_with(SESSION_PREFIX) {
            XML_SESSION
        } else if path.starts_with(USER_PREFIX) {
            XML_USER
        } else if path == PATH_SEAT {
            XML_SEAT
        } else {
            XML_MANAGER
        };
        let mut w = Writer::default();
        w.write_string(xml);
        return simple(reply_ok(state, req, "s", w.buf, Vec::new()));
    }
    if iface == IFACE_PROPS {
        return simple(match member {
            "Get" => handle_properties_get(state, req, path),
            "GetAll" => handle_properties_get_all(state, req, path),
            "Set" => reply_ok(state, req, "", Vec::new(), Vec::new()),
            _ => reply_err(state, req, "org.freedesktop.DBus.Error.UnknownMethod", member),
        });
    }

    if let Some(id) = path.strip_prefix(SESSION_PREFIX) {
        if iface == IFACE_SESSION {
            return match member {
                "Lock" => {
                    set_session_locked(state, Some(id), true);
                    simple(reply_ok(state, req, "", Vec::new(), Vec::new()))
                }
                "Unlock" => {
                    set_session_locked(state, Some(id), false);
                    simple(reply_ok(state, req, "", Vec::new(), Vec::new()))
                }
                "SetLockedHint" => {
                    let mut r = Reader::new(&req.body);
                    let locked = r.read_bool().unwrap_or(false);
                    set_session_locked(state, Some(id), locked);
                    simple(reply_ok(state, req, "", Vec::new(), Vec::new()))
                }
                "Activate" | "Terminate" => {
                    simple(reply_ok(state, req, "", Vec::new(), Vec::new()))
                }
                _ => simple(reply_err(
                    state,
                    req,
                    "org.freedesktop.DBus.Error.UnknownMethod",
                    &format!("unsupported {iface}.{member} on {path}"),
                )),
            };
        }
    }

    match (path, iface, member) {
        (PATH_MANAGER, IFACE_MANAGER, "CreateSession") => {
            handle_create_session(state, req, unix_fd_negotiated)
        }
        (PATH_MANAGER, IFACE_MANAGER, "ReleaseSession") => handle_release_session(state, req),
        (PATH_MANAGER, IFACE_MANAGER, "GetSession") => {
            let mut r = Reader::new(&req.body);
            let id = r.read_string().unwrap_or_default();
            let s = state
                .find_session_by_id(&id)
                .unwrap_or_else(|| state.active_session());
            let mut w = Writer::default();
            w.write_object_path(&s.object_path());
            simple(reply_ok(state, req, "o", w.buf, Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "GetSessionByPID") => {
            let mut r = Reader::new(&req.body);
            let pid = r.read_u32().unwrap_or(0);
            let s = state.find_session_by_pid(pid);
            let mut w = Writer::default();
            w.write_object_path(&s.object_path());
            simple(reply_ok(state, req, "o", w.buf, Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "GetUser") => {
            let mut r = Reader::new(&req.body);
            let uid = r.read_u32().unwrap_or(state.default_uid);
            let mut w = Writer::default();
            w.write_object_path(&format!("{USER_PREFIX}{uid}"));
            simple(reply_ok(state, req, "o", w.buf, Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "ListSessions") => {
            let sessions = state.all_sessions();
            let mut w = Writer::default();
            w.write_array(8, |aw| {
                for s in &sessions {
                    aw.align(8);
                    aw.write_string(&s.id);
                    aw.write_u32(s.uid);
                    aw.write_string(&s.user);
                    aw.write_string(&s.seat);
                    aw.write_object_path(&s.object_path());
                }
            });
            simple(reply_ok(state, req, "a(susso)", w.buf, Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "ListUsers") => {
            let users = state.all_users();
            let mut w = Writer::default();
            w.write_array(8, |aw| {
                for (uid, name, upath) in &users {
                    aw.align(8);
                    aw.write_u32(*uid);
                    aw.write_string(name);
                    aw.write_object_path(upath);
                }
            });
            simple(reply_ok(state, req, "a(uso)", w.buf, Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "CanPowerOff")
        | (PATH_MANAGER, IFACE_MANAGER, "CanReboot") => {
            let mut w = Writer::default();
            w.write_string("yes");
            simple(reply_ok(state, req, "s", w.buf, Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "CanSuspend")
        | (PATH_MANAGER, IFACE_MANAGER, "CanHibernate") => {
            let mut w = Writer::default();
            w.write_string("no");
            simple(reply_ok(state, req, "s", w.buf, Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "PowerOff") => {
            state.record_action("poweroff");
            simple(reply_ok(state, req, "", Vec::new(), Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "Reboot") => {
            state.record_action("reboot");
            simple(reply_ok(state, req, "", Vec::new(), Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "Suspend") => {
            state.record_action("suspend");
            simple(reply_ok(state, req, "", Vec::new(), Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "LockSession") => {
            let mut r = Reader::new(&req.body);
            let id = r.read_string().unwrap_or_default();
            set_session_locked(state, Some(&id), true);
            simple(reply_ok(state, req, "", Vec::new(), Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "UnlockSession") => {
            let mut r = Reader::new(&req.body);
            let id = r.read_string().unwrap_or_default();
            set_session_locked(state, Some(&id), false);
            simple(reply_ok(state, req, "", Vec::new(), Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "LockSessions") => {
            set_session_locked(state, None, true);
            simple(reply_ok(state, req, "", Vec::new(), Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "UnlockSessions") => {
            set_session_locked(state, None, false);
            simple(reply_ok(state, req, "", Vec::new(), Vec::new()))
        }
        _ => simple(reply_err(
            state,
            req,
            "org.freedesktop.DBus.Error.UnknownMethod",
            &format!("unsupported {iface}.{member} on {path}"),
        )),
    }
}

fn wait_for_reply(stream: &mut UnixStream, serial: u32) -> io::Result<DBusMessage> {
    loop {
        let msg = read_message(stream)?;
        if msg.reply_serial == Some(serial)
            && (msg.msg_type == MSG_METHOD_RETURN || msg.msg_type == MSG_ERROR)
        {
            return Ok(msg);
        }
    }
}

fn send_dispatch_result(stream: &mut UnixStream, res: DispatchResult) -> io::Result<()> {
    if let Some(ref reply) = res.reply {
        send_message(stream, reply)?;
    }
    for fd in res.close_after_send {
        unsafe {
            close(fd);
        }
    }
    for sig in &res.signals {
        send_message(stream, sig)?;
    }
    Ok(())
}

fn serve_bus_connection(mut stream: UnixStream, state: Arc<LoginState>) -> io::Result<()> {
    let uid = state.auth_uid.unwrap_or_else(|| unsafe { geteuid() });
    let unix_fd_ok = sasl_client_auth(&mut stream, uid)?;
    state.unix_fd_negotiated.store(unix_fd_ok, Ordering::Relaxed);

    // 1. Call org.freedesktop.DBus.Hello()
    let hello_serial = state.next_serial();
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

    // 2. Claim org.freedesktop.login1
    let req_serial = state.next_serial();
    let mut bw = Writer::default();
    bw.write_string(BUS_NAME);
    bw.write_u32(4); // DBUS_NAME_FLAG_DO_NOT_QUEUE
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
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "RequestName login1 failed",
        ));
    }
    let mut nr = Reader::new(&name_reply.body);
    let rc = nr.read_u32().unwrap_or(0);
    if rc != 1 && rc != 4 {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("org.freedesktop.login1 already owned (code={rc})"),
        ));
    }
    eprintln!(
        "logind-shim: claimed {BUS_NAME} (default_uid={}, auth_uid={uid}, unix_fd={unix_fd_ok})",
        state.default_uid
    );

    loop {
        let msg = read_message(&mut stream)?;
        let res = dispatch(&state, &msg);
        send_dispatch_result(&mut stream, res)?;
    }
}

fn serve_standalone_client(mut stream: UnixStream, state: Arc<LoginState>) -> io::Result<()> {
    let unix_fd_ok = sasl_server_auth(&mut stream)?;
    loop {
        let msg = read_message(&mut stream)?;
        if msg.destination.as_deref() == Some("org.freedesktop.DBus")
            && msg.member.as_deref() == Some("Hello")
        {
            let mut w = Writer::default();
            w.write_string(":1.1");
            let reply = reply_ok(&state, &msg, "s", w.buf, Vec::new());
            send_message(&mut stream, &reply)?;
            continue;
        }
        let res = dispatch_with_unix_fd(&state, &msg, unix_fd_ok);
        send_dispatch_result(&mut stream, res)?;
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut bus_socket = String::from("/run/dbus/system_bus_socket");
    let mut listen_socket: Option<String> = None;
    let mut shutdown_file: Option<String> = None;
    let mut run_dir = std::env::var("DROIDLINUX_RUN_DIR").ok();
    let mut rootfs_dir = std::env::var("DROIDLINUX_ROOTFS").ok();
    let mut default_uid: u32 = 1000;
    let mut auth_uid: Option<u32> = None;
    let mut default_user = String::from("user");

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--bus-socket" if i + 1 < args.len() => {
                i += 1;
                bus_socket = args[i].clone();
            }
            "--listen" if i + 1 < args.len() => {
                i += 1;
                listen_socket = Some(args[i].clone());
            }
            "--shutdown-file" if i + 1 < args.len() => {
                i += 1;
                shutdown_file = Some(args[i].clone());
            }
            "--run-dir" if i + 1 < args.len() => {
                i += 1;
                run_dir = Some(args[i].clone());
            }
            "--rootfs" if i + 1 < args.len() => {
                i += 1;
                rootfs_dir = Some(args[i].clone());
            }
            "--uid" if i + 1 < args.len() => {
                i += 1;
                default_uid = match args[i].parse::<u32>() {
                    Ok(v) => v,
                    Err(_) => {
                        eprintln!("logind-shim: invalid --uid value: {}", args[i]);
                        std::process::exit(2);
                    }
                };
            }
            "--auth-uid" if i + 1 < args.len() => {
                i += 1;
                auth_uid = Some(match args[i].parse::<u32>() {
                    Ok(v) => v,
                    Err(_) => {
                        eprintln!("logind-shim: invalid --auth-uid value: {}", args[i]);
                        std::process::exit(2);
                    }
                });
            }
            "--user" if i + 1 < args.len() => {
                i += 1;
                default_user = args[i].clone();
            }
            "-h" | "--help" => {
                println!(
                    "Usage: logind-shim [--bus-socket PATH | --listen PATH] [--uid N] [--auth-uid N] [--user NAME] [--run-dir DIR] [--rootfs DIR] [--shutdown-file PATH]"
                );
                return;
            }
            other => {
                eprintln!("logind-shim: unknown arg: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let state = Arc::new(LoginState {
        default_uid,
        auth_uid,
        default_user,
        run_dir,
        rootfs_dir,
        unix_fd_negotiated: AtomicBool::new(false),
        next_serial: AtomicU32::new(1),
        next_session_num: AtomicU32::new(1),
        shutdown_file,
        fallback_locked: AtomicBool::new(false),
        sessions: Mutex::new(Vec::new()),
        scope_uids: Mutex::new(Vec::new()),
    });

    if state.default_uid > 0 {
        state.ensure_runtime_dir(state.default_uid);
    }

    if let Some(listen_path) = listen_socket {
        let _ = fs::remove_file(&listen_path);
        let listener = UnixListener::bind(&listen_path).expect("bind standalone socket");
        eprintln!("logind-shim: listening standalone on {listen_path}");
        for conn in listener.incoming() {
            if let Ok(stream) = conn {
                let st = Arc::clone(&state);
                thread::spawn(move || {
                    let _ = serve_standalone_client(stream, st);
                });
            }
        }
    } else {
        let stream = UnixStream::connect(&bus_socket).unwrap_or_else(|e| {
            eprintln!("logind-shim: connect {bus_socket} failed: {e}");
            std::process::exit(1);
        });
        if let Err(e) = serve_bus_connection(stream, state) {
            eprintln!("logind-shim: session ended: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state() -> LoginState {
        LoginState {
            default_uid: 1000,
            auth_uid: Some(0),
            default_user: "ubuntu".into(),
            run_dir: None,
            rootfs_dir: None,
            unix_fd_negotiated: AtomicBool::new(true),
            next_serial: AtomicU32::new(1),
            next_session_num: AtomicU32::new(1),
            shutdown_file: None,
            fallback_locked: AtomicBool::new(false),
            sessions: Mutex::new(Vec::new()),
            scope_uids: Mutex::new(Vec::new()),
        }
    }

    #[test]
    fn legacy_static_fallback_when_no_sessions() {
        let st = test_state();
        let req = DBusMessage {
            msg_type: MSG_METHOD_CALL,
            serial: 1,
            path: Some(PATH_MANAGER.into()),
            interface: Some(IFACE_MANAGER.into()),
            member: Some("ListSessions".into()),
            ..Default::default()
        };
        let res = dispatch(&st, &req);
        let reply = res.reply.unwrap();
        assert_eq!(reply.msg_type, MSG_METHOD_RETURN);
        assert_eq!(reply.signature, "a(susso)");
        let mut r = Reader::new(&reply.body);
        let _arr_len = r.read_u32().unwrap();
        r.align(8);
        assert_eq!(r.read_string().unwrap(), "c1");
        assert_eq!(r.read_u32().unwrap(), 1000);
        assert_eq!(r.read_string().unwrap(), "ubuntu");
    }

    #[test]
    fn create_list_and_release_dynamic_sessions() {
        let tmp = std::env::temp_dir().join(format!("dl-logind-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut st = test_state();
        st.run_dir = Some(tmp.to_string_lossy().into_owned());

        let mut w = Writer::default();
        w.write_u32(108);
        w.write_u32(4242);
        w.write_string("greetd");
        w.write_string("wayland");
        w.write_string("greeter");
        w.write_string("");
        w.write_string("seat0");
        w.write_u32(0);
        w.write_string("");
        w.write_string("");
        w.write_bool(false);
        w.write_string("");
        w.write_string("");
        let create_req = DBusMessage {
            msg_type: MSG_METHOD_CALL,
            serial: 10,
            path: Some(PATH_MANAGER.into()),
            interface: Some(IFACE_MANAGER.into()),
            member: Some("CreateSession".into()),
            signature: "uusssssussbssa(sv)".into(),
            body: w.buf,
            ..Default::default()
        };
        let res = dispatch(&st, &create_req);
        let reply = res.reply.unwrap();
        assert_eq!(reply.msg_type, MSG_METHOD_RETURN);
        assert_eq!(reply.signature, "soshusub");
        assert_eq!(reply.fds.len(), 1);
        assert_eq!(res.signals.len(), 2); // UserNew + SessionNew
        assert!(tmp.join("user-108").is_dir());

        let mut rr = Reader::new(&reply.body);
        assert_eq!(rr.read_string().unwrap(), "c1");
        assert_eq!(rr.read_string().unwrap(), "/org/freedesktop/login1/session/c1");
        assert_eq!(rr.read_string().unwrap(), "/run/user/108");
        assert_eq!(rr.read_u32().unwrap(), 0);
        assert_eq!(rr.read_u32().unwrap(), 108);
        for fd in res.close_after_send {
            unsafe { close(fd); }
        }

        // Release session c1
        let mut rw = Writer::default();
        rw.write_string("c1");
        let rel_req = DBusMessage {
            msg_type: MSG_METHOD_CALL,
            serial: 11,
            path: Some(PATH_MANAGER.into()),
            interface: Some(IFACE_MANAGER.into()),
            member: Some("ReleaseSession".into()),
            signature: "s".into(),
            body: rw.buf,
            ..Default::default()
        };
        let rel_res = dispatch(&st, &rel_req);
        assert_eq!(rel_res.reply.unwrap().msg_type, MSG_METHOD_RETURN);
        assert_eq!(rel_res.signals.len(), 2); // SessionRemoved + UserRemoved
        assert!(st.sessions.lock().unwrap().is_empty());

        let _ = fs::remove_dir_all(&tmp);
    }
}
