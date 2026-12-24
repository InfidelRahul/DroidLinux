//! DroidLinux `logind-shim`: minimal `org.freedesktop.login1` D-Bus service
//! allowing GNOME Shell (`gnome-shell --nested --wayland`) to run without `systemd`.

mod dbus_wire;

use std::fs;
use std::io::{self, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread;

use dbus_wire::{
    encode_message, read_message, sasl_client_auth, sasl_server_auth, DBusMessage, Reader, Writer,
    MSG_ERROR, MSG_METHOD_CALL, MSG_METHOD_RETURN,
};

extern "C" {
    fn geteuid() -> u32;
}

const BUS_NAME: &str = "org.freedesktop.login1";
const PATH_MANAGER: &str = "/org/freedesktop/login1";
const PATH_SESSION: &str = "/org/freedesktop/login1/session/c1";
const PATH_SEAT: &str = "/org/freedesktop/login1/seat/seat0";
const PATH_USER: &str = "/org/freedesktop/login1/user/_1000";

const IFACE_MANAGER: &str = "org.freedesktop.login1.Manager";
const IFACE_SESSION: &str = "org.freedesktop.login1.Session";
const IFACE_SEAT: &str = "org.freedesktop.login1.Seat";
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
    <method name="GetSession"><arg name="session_id" type="s" direction="in"/><arg name="object_path" type="o" direction="out"/></method>
    <method name="GetSessionByPID"><arg name="pid" type="u" direction="in"/><arg name="object_path" type="o" direction="out"/></method>
    <method name="ListSessions"><arg name="sessions" type="a(susso)" direction="out"/></method>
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
    <method name="ReleaseSession"><arg name="session_id" type="s" direction="in"/></method>
  </interface>
  <node name="session"/>
  <node name="seat"/>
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
    <property name="LockedHint" type="b" access="read"/>
    <property name="Seat" type="(so)" access="read"/>
    <property name="User" type="(uo)" access="read"/>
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

struct LoginState {
    session_uid: u32,
    auth_uid: Option<u32>,
    session_user: String,
    locked: AtomicBool,
    next_serial: AtomicU32,
    shutdown_file: Option<String>,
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
}

fn reply_ok(state: &LoginState, req: &DBusMessage, sig: &str, body: Vec<u8>) -> DBusMessage {
    DBusMessage {
        msg_type: MSG_METHOD_RETURN,
        flags: 0,
        serial: state.next_serial(),
        reply_serial: Some(req.serial),
        destination: req.sender.clone(),
        signature: sig.to_string(),
        body,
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
        Err(_) => return reply_err(state, req, "org.freedesktop.DBus.Error.InvalidArgs", "bad interface"),
    };
    let prop = match r.read_string() {
        Ok(s) => s,
        Err(_) => return reply_err(state, req, "org.freedesktop.DBus.Error.InvalidArgs", "bad property"),
    };

    let mut w = Writer::default();
    match (path, iface.as_str(), prop.as_str()) {
        (PATH_SESSION, IFACE_SESSION, "Id") => w.write_variant_string("c1"),
        (PATH_SESSION, IFACE_SESSION, "Name") => w.write_variant_string(&state.session_user),
        (PATH_SESSION, IFACE_SESSION, "Type") => w.write_variant_string("wayland"),
        (PATH_SESSION, IFACE_SESSION, "Class") => w.write_variant_string("user"),
        (PATH_SESSION, IFACE_SESSION, "State") => w.write_variant_string("active"),
        (PATH_SESSION, IFACE_SESSION, "Active") => w.write_variant_bool(true),
        (PATH_SESSION, IFACE_SESSION, "Remote") => w.write_variant_bool(false),
        (PATH_SESSION, IFACE_SESSION, "LockedHint") => {
            w.write_variant_bool(state.locked.load(Ordering::Relaxed));
        }
        (PATH_SESSION, IFACE_SESSION, "Seat") => w.write_variant_so("seat0", PATH_SEAT),
        (PATH_SESSION, IFACE_SESSION, "User") => w.write_variant_uo(state.session_uid, PATH_USER),
        (PATH_SEAT, IFACE_SEAT, "Id") => w.write_variant_string("seat0"),
        (PATH_SEAT, IFACE_SEAT, "CanGraphical") => w.write_variant_bool(true),
        (PATH_SEAT, IFACE_SEAT, "CanTTY") => w.write_variant_bool(false),
        (PATH_SEAT, IFACE_SEAT, "CanMultiSession") => w.write_variant_bool(false),
        (PATH_SEAT, IFACE_SEAT, "ActiveSession") => w.write_variant_so("c1", PATH_SESSION),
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
    reply_ok(state, req, "v", w.buf)
}

fn handle_properties_get_all(state: &LoginState, req: &DBusMessage, path: &str) -> DBusMessage {
    let mut r = Reader::new(&req.body);
    let iface = r.read_string().unwrap_or_default();
    let mut w = Writer::default();
    w.write_array(8, |aw| match (path, iface.as_str()) {
        (PATH_SESSION, IFACE_SESSION) => {
            aw.write_dict_entry("Id", |v| v.write_variant_string("c1"));
            aw.write_dict_entry("Name", |v| v.write_variant_string(&state.session_user));
            aw.write_dict_entry("Type", |v| v.write_variant_string("wayland"));
            aw.write_dict_entry("Class", |v| v.write_variant_string("user"));
            aw.write_dict_entry("State", |v| v.write_variant_string("active"));
            aw.write_dict_entry("Active", |v| v.write_variant_bool(true));
            aw.write_dict_entry("Remote", |v| v.write_variant_bool(false));
            aw.write_dict_entry("LockedHint", |v| {
                v.write_variant_bool(state.locked.load(Ordering::Relaxed))
            });
            aw.write_dict_entry("Seat", |v| v.write_variant_so("seat0", PATH_SEAT));
            aw.write_dict_entry("User", |v| v.write_variant_uo(state.session_uid, PATH_USER));
        }
        (PATH_SEAT, IFACE_SEAT) => {
            aw.write_dict_entry("Id", |v| v.write_variant_string("seat0"));
            aw.write_dict_entry("CanGraphical", |v| v.write_variant_bool(true));
            aw.write_dict_entry("CanTTY", |v| v.write_variant_bool(false));
            aw.write_dict_entry("CanMultiSession", |v| v.write_variant_bool(false));
            aw.write_dict_entry("ActiveSession", |v| v.write_variant_so("c1", PATH_SESSION));
        }
        (PATH_MANAGER, IFACE_MANAGER) => {
            aw.write_dict_entry("Docked", |v| v.write_variant_bool(false));
            aw.write_dict_entry("LidClosed", |v| v.write_variant_bool(false));
            aw.write_dict_entry("PreparingForShutdown", |v| v.write_variant_bool(false));
            aw.write_dict_entry("PreparingForSleep", |v| v.write_variant_bool(false));
        }
        _ => {}
    });
    reply_ok(state, req, "a{sv}", w.buf)
}

fn dispatch(state: &LoginState, req: &DBusMessage) -> Option<DBusMessage> {
    if req.msg_type != MSG_METHOD_CALL {
        return None;
    }
    let path = req.path.as_deref().unwrap_or("");
    let iface = req.interface.as_deref().unwrap_or("");
    let member = req.member.as_deref().unwrap_or("");

    if iface == IFACE_PEER && member == "Ping" {
        return Some(reply_ok(state, req, "", Vec::new()));
    }
    if iface == IFACE_INTROSPECT && member == "Introspect" {
        let xml = match path {
            PATH_SESSION => XML_SESSION,
            PATH_SEAT => XML_SEAT,
            _ => XML_MANAGER,
        };
        let mut w = Writer::default();
        w.write_string(xml);
        return Some(reply_ok(state, req, "s", w.buf));
    }
    if iface == IFACE_PROPS {
        return Some(match member {
            "Get" => handle_properties_get(state, req, path),
            "GetAll" => handle_properties_get_all(state, req, path),
            "Set" => reply_ok(state, req, "", Vec::new()),
            _ => reply_err(state, req, "org.freedesktop.DBus.Error.UnknownMethod", member),
        });
    }

    match (path, iface, member) {
        (PATH_MANAGER, IFACE_MANAGER, "GetSessionByPID")
        | (PATH_MANAGER, IFACE_MANAGER, "GetSession") => {
            let mut w = Writer::default();
            w.write_object_path(PATH_SESSION);
            Some(reply_ok(state, req, "o", w.buf))
        }
        (PATH_MANAGER, IFACE_MANAGER, "ListSessions") => {
            let mut w = Writer::default();
            w.write_array(8, |aw| {
                aw.align(8);
                aw.write_string("c1");
                aw.write_u32(state.session_uid);
                aw.write_string(&state.session_user);
                aw.write_string("seat0");
                aw.write_object_path(PATH_SESSION);
            });
            Some(reply_ok(state, req, "a(susso)", w.buf))
        }
        (PATH_MANAGER, IFACE_MANAGER, "CanPowerOff")
        | (PATH_MANAGER, IFACE_MANAGER, "CanReboot") => {
            let mut w = Writer::default();
            w.write_string("yes");
            Some(reply_ok(state, req, "s", w.buf))
        }
        (PATH_MANAGER, IFACE_MANAGER, "CanSuspend")
        | (PATH_MANAGER, IFACE_MANAGER, "CanHibernate") => {
            let mut w = Writer::default();
            w.write_string("no");
            Some(reply_ok(state, req, "s", w.buf))
        }
        (PATH_MANAGER, IFACE_MANAGER, "PowerOff") => {
            state.record_action("poweroff");
            Some(reply_ok(state, req, "", Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "Reboot") => {
            state.record_action("reboot");
            Some(reply_ok(state, req, "", Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "Suspend") => {
            state.record_action("suspend");
            Some(reply_ok(state, req, "", Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "LockSession")
        | (PATH_MANAGER, IFACE_MANAGER, "LockSessions")
        | (PATH_SESSION, IFACE_SESSION, "Lock") => {
            state.locked.store(true, Ordering::Relaxed);
            Some(reply_ok(state, req, "", Vec::new()))
        }
        (PATH_MANAGER, IFACE_MANAGER, "UnlockSession")
        | (PATH_MANAGER, IFACE_MANAGER, "UnlockSessions")
        | (PATH_SESSION, IFACE_SESSION, "Unlock") => {
            state.locked.store(false, Ordering::Relaxed);
            Some(reply_ok(state, req, "", Vec::new()))
        }
        (PATH_SESSION, IFACE_SESSION, "SetLockedHint") => {
            let mut r = Reader::new(&req.body);
            let locked = r.read_bool().unwrap_or(false);
            state.locked.store(locked, Ordering::Relaxed);
            Some(reply_ok(state, req, "", Vec::new()))
        }
        (PATH_SESSION, IFACE_SESSION, "Activate")
        | (PATH_SESSION, IFACE_SESSION, "Terminate")
        | (PATH_MANAGER, IFACE_MANAGER, "ReleaseSession") => {
            Some(reply_ok(state, req, "", Vec::new()))
        }
        _ => Some(reply_err(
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

fn serve_bus_connection(mut stream: UnixStream, state: Arc<LoginState>) -> io::Result<()> {
    let uid = state.auth_uid.unwrap_or_else(|| unsafe { geteuid() });
    sasl_client_auth(&mut stream, uid)?;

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
    stream.write_all(&encode_message(&hello))?;
    stream.flush()?;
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
    stream.write_all(&encode_message(&req_name))?;
    stream.flush()?;
    let name_reply = wait_for_reply(&mut stream, req_serial)?;
    if name_reply.msg_type == MSG_ERROR {
        return Err(io::Error::new(io::ErrorKind::AddrInUse, "RequestName login1 failed"));
    }
    let mut nr = Reader::new(&name_reply.body);
    let rc = nr.read_u32().unwrap_or(0);
    if rc != 1 && rc != 4 {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("org.freedesktop.login1 already owned (code={rc})"),
        ));
    }
    eprintln!("logind-shim: claimed {BUS_NAME} (uid={}, user={})", state.session_uid, state.session_user);

    loop {
        let msg = read_message(&mut stream)?;
        if let Some(reply) = dispatch(&state, &msg) {
            stream.write_all(&encode_message(&reply))?;
            stream.flush()?;
        }
    }
}

fn serve_standalone_client(mut stream: UnixStream, state: Arc<LoginState>) -> io::Result<()> {
    sasl_server_auth(&mut stream)?;
    loop {
        let msg = read_message(&mut stream)?;
        if msg.destination.as_deref() == Some("org.freedesktop.DBus")
            && msg.member.as_deref() == Some("Hello")
        {
            let mut w = Writer::default();
            w.write_string(":1.1");
            let reply = reply_ok(&state, &msg, "s", w.buf);
            stream.write_all(&encode_message(&reply))?;
            stream.flush()?;
            continue;
        }
        if let Some(reply) = dispatch(&state, &msg) {
            stream.write_all(&encode_message(&reply))?;
            stream.flush()?;
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut bus_socket = String::from("/run/dbus/system_bus_socket");
    let mut listen_socket: Option<String> = None;
    let mut shutdown_file: Option<String> = None;
    let mut session_uid: u32 = 1000;
    let mut auth_uid: Option<u32> = None;
    let mut session_user = String::from("ubuntu");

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
            "--uid" if i + 1 < args.len() => {
                i += 1;
                session_uid = args[i].parse().unwrap_or(1000);
            }
            "--auth-uid" if i + 1 < args.len() => {
                i += 1;
                auth_uid = Some(args[i].parse().unwrap_or(1000));
            }
            "--user" if i + 1 < args.len() => {
                i += 1;
                session_user = args[i].clone();
            }
            "-h" | "--help" => {
                println!(
                    "Usage: logind-shim [--bus-socket PATH | --listen PATH] [--uid N] [--auth-uid N] [--user NAME] [--shutdown-file PATH]"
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
        session_uid,
        auth_uid,
        session_user,
        locked: AtomicBool::new(false),
        next_serial: AtomicU32::new(1),
        shutdown_file,
    });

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
