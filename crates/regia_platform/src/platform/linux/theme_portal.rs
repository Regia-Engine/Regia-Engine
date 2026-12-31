// SPDX-License-Identifier: MPL-2.0
//! Native Linux OS color-scheme feed over the XDG Desktop Portal Settings D-Bus interface.
//!
//! Speaks the minimal freedesktop D-Bus v1 wire protocol (EXTERNAL SASL auth, `Hello`,
//! `org.freedesktop.portal.Settings.ReadOne` with v1 `Read` fallback, `AddMatch`, and live
//! `SettingChanged` signals) directly over the session bus Unix socket (`DBUS_SESSION_BUS_ADDRESS`
//! or `$XDG_RUNTIME_DIR/bus`) with no external crate or subprocess dependency.
//!
//! Protocol references:
//! - D-Bus Specification (Server Addresses, Authentication Protocol, Message Protocol):
//!   <https://dbus.freedesktop.org/doc/dbus-specification.html>
//! - XDG Desktop Portal Settings Interface (`org.freedesktop.appearance`, `color-scheme`):
//!   <https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Settings.html>

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::system_theme::{PortalColorScheme, SystemThemeBackend};

const DBUS_SERVICE: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_INTERFACE: &str = "org.freedesktop.DBus";

const PORTAL_SERVICE: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SETTINGS_INTERFACE: &str = "org.freedesktop.portal.Settings";
const APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";
const COLOR_SCHEME_KEY: &str = "color-scheme";

const SETTING_CHANGED_MATCH: &str = "type='signal',sender='org.freedesktop.portal.Desktop',path='/org/freedesktop/portal/desktop',interface='org.freedesktop.portal.Settings',member='SettingChanged'";

const ERROR_UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const ERROR_PORTAL_NOT_FOUND: &str = "org.freedesktop.portal.Error.NotFound";

const MSG_TYPE_METHOD_CALL: u8 = 1;
const MSG_TYPE_METHOD_RETURN: u8 = 2;
const MSG_TYPE_ERROR: u8 = 3;
const MSG_TYPE_SIGNAL: u8 = 4;

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_ERROR_NAME: u8 = 4;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SIGNATURE: u8 = 8;

/// Bounded timeout for the initial handshake and query so an unresponsive bus never stalls boot.
const IO_TIMEOUT: Duration = Duration::from_millis(500);
/// Upper bound on an auth line from the D-Bus daemon.
const MAX_AUTH_LINE_LEN: usize = 4096;
/// Upper bound on D-Bus header fields array bytes.
const MAX_FIELDS_LEN: usize = 64 << 10;
/// Upper bound on a D-Bus message body we accept.
const MAX_BODY_LEN: usize = 1 << 20;
/// Maximum nested variant depth when unwrapping `color-scheme` (`Read` double-wraps `v(v(u))`).
const MAX_VARIANT_DEPTH: usize = 4;
/// Maximum interleaved messages skipped while awaiting one RPC reply.
const MAX_SKIPPED_MESSAGES: usize = 32;
/// Reads of one drain of the watched socket, each of up to 8 KiB. A peer that never pauses gives
/// the watcher a stop check at least this often.
const MAX_READS_PER_DRAIN: usize = 8;

/// Parsed Unix-domain session bus address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BusAddress {
    /// Filesystem socket path (`unix:path=...`).
    Path(PathBuf),
    /// Linux abstract namespace socket (`unix:abstract=...`).
    Abstract(Vec<u8>),
}

/// Resolves candidate Unix-domain session bus addresses from `DBUS_SESSION_BUS_ADDRESS` and
/// `XDG_RUNTIME_DIR` per the D-Bus server address specification.
pub(crate) fn parse_bus_addresses(dbus_addr: Option<&str>, xdg_runtime_dir: Option<&str>) -> Vec<BusAddress> {
    let mut out = Vec::new();
    if let Some(raw) = dbus_addr.map(str::trim).filter(|s| !s.is_empty()) {
        for entry in raw.split(';') {
            let Some(rest) = entry.trim().strip_prefix("unix:") else {
                continue;
            };
            for pair in rest.split(',') {
                let Some((key, value)) = pair.split_once('=') else {
                    continue;
                };
                match key {
                    "path" => {
                        let decoded = percent_decode(value.as_bytes());
                        if !decoded.is_empty() {
                            out.push(BusAddress::Path(PathBuf::from(OsString::from_vec(decoded))));
                        }
                    }
                    "abstract" => {
                        let decoded = percent_decode(value.as_bytes());
                        if !decoded.is_empty() {
                            out.push(BusAddress::Abstract(decoded));
                        }
                    }
                    "runtime" if value == "yes" => {
                        if let Some(dir) = xdg_runtime_dir.filter(|d| !d.is_empty()) {
                            out.push(BusAddress::Path(PathBuf::from(dir).join("bus")));
                        }
                    }
                    _ => {}
                }
            }
        }
        return out;
    }
    if let Some(dir) = xdg_runtime_dir.filter(|d| !d.is_empty()) {
        out.push(BusAddress::Path(PathBuf::from(dir).join("bus")));
    }
    out
}

#[cfg(all(test, has_window))]
thread_local! {
    static SESSION_BUS_OVERRIDE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Test-only session-bus address. A process-wide env write races other tests in this process.
#[cfg(all(test, has_window))]
pub(crate) fn set_session_bus_override(addr: Option<String>) {
    SESSION_BUS_OVERRIDE.with(|slot| *slot.borrow_mut() = addr);
}

#[cfg(has_window)]
fn env_bus_addresses() -> Vec<BusAddress> {
    #[cfg(test)]
    {
        let overridden = SESSION_BUS_OVERRIDE.with(|slot| slot.borrow().clone());
        if let Some(addr) = overridden {
            return parse_bus_addresses(Some(&addr), None);
        }
    }
    let dbus_addr = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok();
    let xdg_runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok();
    parse_bus_addresses(dbus_addr.as_deref(), xdg_runtime_dir.as_deref())
}

fn percent_decode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%'
            && let (Some(hi), Some(lo)) = (
                input.get(i + 1).and_then(|&b| hex_nibble(b)),
                input.get(i + 2).and_then(|&b| hex_nibble(b)),
            )
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn connect_bus_address(addr: &BusAddress) -> io::Result<UnixStream> {
    match addr {
        BusAddress::Path(path) => UnixStream::connect(path),
        BusAddress::Abstract(name) => {
            let sock_addr = SocketAddr::from_abstract_name(name)?;
            UnixStream::connect_addr(&sock_addr)
        }
    }
}

fn read_auth_line(stream: &mut UnixStream) -> Result<String, String> {
    let mut buf = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    while buf.len() < MAX_AUTH_LINE_LEN {
        stream
            .read_exact(&mut byte)
            .map_err(|err| format!("D-Bus auth read failed: {err}"))?;
        buf.push(byte[0]);
        if byte[0] == b'\n' {
            let line = String::from_utf8(buf).map_err(|_| "D-Bus auth line is not UTF-8".to_owned())?;
            return Ok(line);
        }
    }
    Err("D-Bus auth line exceeded limit".to_owned())
}

fn authenticate(stream: &mut UnixStream) -> Result<(), String> {
    // SAFETY: geteuid takes no arguments and cannot fail.
    let euid = unsafe { libc::geteuid() };
    let euid_hex = hex_encode(euid.to_string().as_bytes());
    let mut init = Vec::with_capacity(1 + 14 + euid_hex.len() + 2);
    init.push(0);
    init.extend_from_slice(b"AUTH EXTERNAL ");
    init.extend_from_slice(euid_hex.as_bytes());
    init.extend_from_slice(b"\r\n");
    stream
        .write_all(&init)
        .and_then(|()| stream.flush())
        .map_err(|err| format!("D-Bus auth write failed: {err}"))?;

    let reply = read_auth_line(stream)?;
    if reply.starts_with("OK ") {
        stream
            .write_all(b"BEGIN\r\n")
            .and_then(|()| stream.flush())
            .map_err(|err| format!("D-Bus BEGIN write failed: {err}"))?;
        return Ok(());
    }
    if reply.starts_with("REJECTED") {
        // Retry with empty initial response for daemons that request credentials via DATA.
        stream
            .write_all(b"AUTH EXTERNAL\r\n")
            .and_then(|()| stream.flush())
            .map_err(|err| format!("D-Bus retry auth write failed: {err}"))?;
        let mut second = read_auth_line(stream)?;
        if second.starts_with("DATA") {
            stream
                .write_all(b"DATA\r\n")
                .and_then(|()| stream.flush())
                .map_err(|err| format!("D-Bus DATA write failed: {err}"))?;
            second = read_auth_line(stream)?;
        }
        if second.starts_with("OK ") {
            stream
                .write_all(b"BEGIN\r\n")
                .and_then(|()| stream.flush())
                .map_err(|err| format!("D-Bus BEGIN write failed: {err}"))?;
            return Ok(());
        }
    }
    Err(format!("D-Bus SASL authentication failed: {}", reply.trim()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn from_byte(b: u8) -> Result<Self, String> {
        match b {
            b'l' => Ok(Self::Little),
            b'B' => Ok(Self::Big),
            other => Err(format!("invalid D-Bus endian marker: 0x{other:02x}")),
        }
    }

    fn read_u32(self, bytes: &[u8]) -> Option<u32> {
        let arr: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
        Some(match self {
            Self::Little => u32::from_le_bytes(arr),
            Self::Big => u32::from_be_bytes(arr),
        })
    }
}

#[derive(Debug)]
struct DbusMessage {
    endian: Endian,
    msg_type: u8,
    path: Option<String>,
    interface: Option<String>,
    member: Option<String>,
    error_name: Option<String>,
    reply_serial: Option<u32>,
    body: Vec<u8>,
}

fn pad_to(buf: &mut Vec<u8>, align: usize) {
    let next = buf.len().next_multiple_of(align);
    buf.resize(next, 0);
}

fn push_string(buf: &mut Vec<u8>, value: &str) {
    pad_to(buf, 4);
    buf.extend_from_slice(&(value.len() as u32).to_le_bytes());
    buf.extend_from_slice(value.as_bytes());
    buf.push(0);
}

fn push_header_string(fields: &mut Vec<u8>, code: u8, sig: u8, value: &str) {
    pad_to(fields, 8);
    fields.push(code);
    fields.push(1);
    fields.push(sig);
    fields.push(0);
    push_string(fields, value);
}

fn push_header_signature(fields: &mut Vec<u8>, code: u8, sig: &str) {
    pad_to(fields, 8);
    fields.push(code);
    fields.push(1);
    fields.push(b'g');
    fields.push(0);
    fields.push(sig.len() as u8);
    fields.extend_from_slice(sig.as_bytes());
    fields.push(0);
}

struct MethodCall<'a> {
    dest: &'a str,
    path: &'a str,
    interface: &'a str,
    member: &'a str,
    signature: &'a str,
    body: &'a [u8],
}

fn encode_method_call(serial: u32, call: &MethodCall<'_>) -> Vec<u8> {
    let mut fields = Vec::with_capacity(128);
    push_header_string(&mut fields, FIELD_PATH, b'o', call.path);
    push_header_string(&mut fields, FIELD_INTERFACE, b's', call.interface);
    push_header_string(&mut fields, FIELD_MEMBER, b's', call.member);
    push_header_string(&mut fields, FIELD_DESTINATION, b's', call.dest);
    if !call.signature.is_empty() {
        push_header_signature(&mut fields, FIELD_SIGNATURE, call.signature);
    }

    let mut msg = Vec::with_capacity(16 + fields.len() + 8 + call.body.len());
    msg.push(b'l');
    msg.push(MSG_TYPE_METHOD_CALL);
    msg.push(0);
    msg.push(1);
    msg.extend_from_slice(&(call.body.len() as u32).to_le_bytes());
    msg.extend_from_slice(&serial.to_le_bytes());
    msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    msg.extend_from_slice(&fields);
    pad_to(&mut msg, 8);
    msg.extend_from_slice(call.body);
    msg
}

fn read_dbus_str<'a>(buf: &'a [u8], endian: Endian, pos: &mut usize) -> Option<&'a str> {
    let aligned = pos.next_multiple_of(4);
    let len = endian.read_u32(buf.get(aligned..aligned + 4)?)? as usize;
    let start = aligned.checked_add(4)?;
    let end = start.checked_add(len)?;
    let bytes = buf.get(start..end)?;
    if *buf.get(end)? != 0 {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    *pos = end.checked_add(1)?;
    Some(text)
}

fn read_dbus_sig<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a str> {
    let len = *buf.get(*pos)? as usize;
    let start = pos.checked_add(1)?;
    let end = start.checked_add(len)?;
    let bytes = buf.get(start..end)?;
    if *buf.get(end)? != 0 {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    *pos = end.checked_add(1)?;
    Some(text)
}

fn read_message(reader: &mut impl Read) -> Result<DbusMessage, String> {
    let mut fixed = [0u8; 16];
    reader
        .read_exact(&mut fixed)
        .map_err(|err| format!("D-Bus header read failed: {err}"))?;
    let endian = Endian::from_byte(fixed[0])?;
    let msg_type = fixed[1];
    let version = fixed[3];
    if version != 1 {
        return Err(format!("unsupported D-Bus protocol version: {version}"));
    }
    let body_len = endian
        .read_u32(&fixed[4..8])
        .ok_or_else(|| "missing body length".to_owned())? as usize;
    let fields_len = endian
        .read_u32(&fixed[12..16])
        .ok_or_else(|| "missing fields length".to_owned())? as usize;
    if fields_len > MAX_FIELDS_LEN {
        return Err(format!("D-Bus header fields exceed limit ({fields_len} bytes)"));
    }
    if body_len > MAX_BODY_LEN {
        return Err(format!("D-Bus body exceeds limit ({body_len} bytes)"));
    }

    let padded_fields = fields_len.next_multiple_of(8);
    let mut fields_buf = vec![0u8; padded_fields];
    reader
        .read_exact(&mut fields_buf)
        .map_err(|err| format!("D-Bus header fields read failed: {err}"))?;
    let mut body = vec![0u8; body_len];
    reader
        .read_exact(&mut body)
        .map_err(|err| format!("D-Bus body read failed: {err}"))?;

    let fields = &fields_buf[..fields_len];
    let mut pos = 0usize;
    let mut path = None;
    let mut interface = None;
    let mut member = None;
    let mut error_name = None;
    let mut reply_serial = None;

    while pos < fields.len() {
        pos = pos.next_multiple_of(8);
        if pos >= fields.len() {
            break;
        }
        let code = fields[pos];
        pos += 1;
        let sig =
            read_dbus_sig(fields, &mut pos).ok_or_else(|| "malformed D-Bus field signature".to_owned())?;
        match sig {
            "o" | "s" => {
                let value = read_dbus_str(fields, endian, &mut pos)
                    .ok_or_else(|| "malformed D-Bus field string".to_owned())?;
                match code {
                    FIELD_PATH => path = Some(value.to_owned()),
                    FIELD_INTERFACE => interface = Some(value.to_owned()),
                    FIELD_MEMBER => member = Some(value.to_owned()),
                    FIELD_ERROR_NAME => error_name = Some(value.to_owned()),
                    _ => {}
                }
            }
            "g" => {
                let _ = read_dbus_sig(fields, &mut pos)
                    .ok_or_else(|| "malformed D-Bus signature field value".to_owned())?;
            }
            "u" | "i" | "b" | "h" => {
                let aligned = pos.next_multiple_of(4);
                let val = endian
                    .read_u32(
                        fields
                            .get(aligned..aligned + 4)
                            .ok_or_else(|| "truncated u32 field".to_owned())?,
                    )
                    .ok_or_else(|| "truncated u32 field".to_owned())?;
                pos = aligned + 4;
                if code == FIELD_REPLY_SERIAL && sig == "u" {
                    reply_serial = Some(val);
                }
            }
            "y" => {
                pos = pos
                    .checked_add(1)
                    .filter(|&p| p <= fields.len())
                    .ok_or_else(|| "truncated byte field".to_owned())?;
            }
            "n" | "q" => {
                let aligned = pos.next_multiple_of(2);
                pos = aligned
                    .checked_add(2)
                    .filter(|&p| p <= fields.len())
                    .ok_or_else(|| "truncated u16 field".to_owned())?;
            }
            "x" | "t" | "d" => {
                let aligned = pos.next_multiple_of(8);
                pos = aligned
                    .checked_add(8)
                    .filter(|&p| p <= fields.len())
                    .ok_or_else(|| "truncated u64 field".to_owned())?;
            }
            // Signature `au` is not a header-field type. UNIX_FDS is a UINT32 and is
            // handled with the other `u` fields. Skip `au` so a peer that sends it
            // does not hide a reply serial that follows; aborting the message drops
            // the portal feed.
            "au" => {
                let aligned = pos.next_multiple_of(4);
                let nbytes = endian
                    .read_u32(
                        fields
                            .get(aligned..aligned + 4)
                            .ok_or_else(|| "truncated au header".to_owned())?,
                    )
                    .ok_or_else(|| "truncated au header".to_owned())? as usize;
                pos = aligned
                    .checked_add(4)
                    .and_then(|start| start.checked_add(nbytes))
                    .filter(|&end| end <= fields.len())
                    .ok_or_else(|| "truncated au header".to_owned())?;
            }
            // A header field this client does not need must not drop the socket. The body
            // length is already known, so stopping here leaves the stream aligned. Fields
            // parsed earlier (reply serial, member, path) still stand.
            _ => break,
        }
    }

    Ok(DbusMessage {
        endian,
        msg_type,
        path,
        interface,
        member,
        error_name,
        reply_serial,
        body,
    })
}

fn decode_variant_u32(body: &[u8], endian: Endian, pos: &mut usize, depth: usize) -> Option<u32> {
    if depth >= MAX_VARIANT_DEPTH {
        return None;
    }
    let sig = read_dbus_sig(body, pos)?;
    match sig {
        "u" => {
            let aligned = pos.next_multiple_of(4);
            let value = endian.read_u32(body.get(aligned..aligned + 4)?)?;
            *pos = aligned + 4;
            Some(value)
        }
        "v" => decode_variant_u32(body, endian, pos, depth + 1),
        _ => None,
    }
}

fn decode_color_scheme_reply(msg: &DbusMessage) -> Option<PortalColorScheme> {
    let mut pos = 0;
    let value = decode_variant_u32(&msg.body, msg.endian, &mut pos, 0)?;
    PortalColorScheme::from_portal_value(value)
}

fn decode_setting_changed(msg: &DbusMessage) -> Option<PortalColorScheme> {
    if msg.msg_type != MSG_TYPE_SIGNAL {
        return None;
    }
    if msg.interface.as_deref() != Some(SETTINGS_INTERFACE) || msg.member.as_deref() != Some("SettingChanged")
    {
        return None;
    }
    if msg.path.as_deref().is_some_and(|p| p != PORTAL_PATH) {
        return None;
    }
    let mut pos = 0;
    let namespace = read_dbus_str(&msg.body, msg.endian, &mut pos)?;
    let key = read_dbus_str(&msg.body, msg.endian, &mut pos)?;
    if namespace != APPEARANCE_NAMESPACE || key != COLOR_SCHEME_KEY {
        return None;
    }
    let value = decode_variant_u32(&msg.body, msg.endian, &mut pos, 0)?;
    PortalColorScheme::from_portal_value(value)
}

fn next_call_serial(next_serial: &mut u32) -> u32 {
    let serial = *next_serial;
    *next_serial = next_serial.checked_add(1).unwrap_or(1);
    serial
}

fn send_call_and_await_reply(
    stream: &mut UnixStream,
    next_serial: &mut u32,
    call: &MethodCall<'_>,
) -> Result<DbusMessage, String> {
    let serial = next_call_serial(next_serial);
    let encoded = encode_method_call(serial, call);
    stream
        .write_all(&encoded)
        .and_then(|()| stream.flush())
        .map_err(|err| format!("D-Bus {} write failed: {err}", call.member))?;

    for _ in 0..=MAX_SKIPPED_MESSAGES {
        let msg = read_message(stream)?;
        if msg.reply_serial == Some(serial) && matches!(msg.msg_type, MSG_TYPE_METHOD_RETURN | MSG_TYPE_ERROR)
        {
            return Ok(msg);
        }
    }
    Err(format!("D-Bus {} reply not received", call.member))
}

enum PortalQueryOutcome {
    Present(Option<PortalColorScheme>),
    Absent(String),
}

fn query_portal_color_scheme(
    stream: &mut UnixStream,
    next_serial: &mut u32,
) -> Result<PortalQueryOutcome, String> {
    let hello = send_call_and_await_reply(
        stream,
        next_serial,
        &MethodCall {
            dest: DBUS_SERVICE,
            path: DBUS_PATH,
            interface: DBUS_INTERFACE,
            member: "Hello",
            signature: "",
            body: &[],
        },
    )?;
    if hello.msg_type != MSG_TYPE_METHOD_RETURN {
        let name = hello.error_name.unwrap_or_else(|| "unknown error".to_owned());
        return Err(format!("D-Bus Hello failed: {name}"));
    }

    let mut args = Vec::with_capacity(64);
    push_string(&mut args, APPEARANCE_NAMESPACE);
    push_string(&mut args, COLOR_SCHEME_KEY);

    let reply = send_call_and_await_reply(
        stream,
        next_serial,
        &MethodCall {
            dest: PORTAL_SERVICE,
            path: PORTAL_PATH,
            interface: SETTINGS_INTERFACE,
            member: "ReadOne",
            signature: "ss",
            body: &args,
        },
    )?;

    match reply.msg_type {
        MSG_TYPE_METHOD_RETURN => Ok(PortalQueryOutcome::Present(decode_color_scheme_reply(&reply))),
        MSG_TYPE_ERROR => {
            let err_name = reply.error_name.as_deref().unwrap_or("");
            if err_name == ERROR_UNKNOWN_METHOD {
                // Settings portal v1 exposes `Read` (nested variant) instead of v2 `ReadOne`.
                let v1 = send_call_and_await_reply(
                    stream,
                    next_serial,
                    &MethodCall {
                        dest: PORTAL_SERVICE,
                        path: PORTAL_PATH,
                        interface: SETTINGS_INTERFACE,
                        member: "Read",
                        signature: "ss",
                        body: &args,
                    },
                )?;
                match v1.msg_type {
                    MSG_TYPE_METHOD_RETURN => Ok(PortalQueryOutcome::Present(decode_color_scheme_reply(&v1))),
                    MSG_TYPE_ERROR if v1.error_name.as_deref() == Some(ERROR_PORTAL_NOT_FOUND) => {
                        Ok(PortalQueryOutcome::Present(None))
                    }
                    MSG_TYPE_ERROR => Ok(PortalQueryOutcome::Absent(
                        v1.error_name.unwrap_or_else(|| "portal Read failed".to_owned()),
                    )),
                    _ => Ok(PortalQueryOutcome::Absent(
                        "unexpected portal Read reply".to_owned(),
                    )),
                }
            } else if err_name == ERROR_PORTAL_NOT_FOUND {
                Ok(PortalQueryOutcome::Present(None))
            } else {
                Ok(PortalQueryOutcome::Absent(if err_name.is_empty() {
                    "portal ReadOne error".to_owned()
                } else {
                    err_name.to_owned()
                }))
            }
        }
        _ => Ok(PortalQueryOutcome::Absent("unexpected portal reply".to_owned())),
    }
}

/// One-shot synchronous query of the Linux XDG Desktop Portal `color-scheme` preference.
/// Returns `Some(true)` for dark, `Some(false)` for light, and `None` when the bus or portal is
/// absent or reports no preference.
#[cfg(has_window)]
pub(crate) fn query_system_dark_appearance() -> Option<bool> {
    for addr in env_bus_addresses() {
        let Ok(mut stream) = connect_bus_address(&addr) else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        if authenticate(&mut stream).is_err() {
            continue;
        }
        let mut next_serial = 1;
        if let Ok(PortalQueryOutcome::Present(scheme)) =
            query_portal_color_scheme(&mut stream, &mut next_serial)
        {
            return scheme.and_then(PortalColorScheme::as_dark);
        }
    }
    None
}

/// Live XDG Desktop Portal Settings watcher over the session D-Bus.
pub(crate) struct XdgPortalThemeBackend {
    initial: Option<PortalColorScheme>,
    rx: Receiver<PortalColorScheme>,
    available: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    wake_thread: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl Drop for XdgPortalThemeBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.wake_thread.write_all(&[1]);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::warn!(target: "regia_platform", "Linux theme portal watcher thread panicked");
        }
    }
}

impl SystemThemeBackend for XdgPortalThemeBackend {
    fn initial(&self) -> Option<PortalColorScheme> {
        self.initial
    }

    fn poll_changes(&mut self) -> Vec<PortalColorScheme> {
        self.rx.try_iter().collect()
    }

    fn is_available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }
}

impl XdgPortalThemeBackend {
    /// Connects to the session bus from the process environment, reads the initial color scheme,
    /// and starts the live `SettingChanged` watcher thread.
    #[cfg(has_window)]
    pub(crate) fn connect_default(wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        let addresses = env_bus_addresses();
        if addresses.is_empty() {
            return Err("no D-Bus session bus address in environment".to_owned());
        }
        let mut last_err = "no reachable D-Bus session bus".to_owned();
        for addr in addresses {
            match Self::connect_address(&addr, Arc::clone(&wake)) {
                Ok(backend) => return Ok(backend),
                Err(err) => last_err = err,
            }
        }
        Err(last_err)
    }

    /// Connects to one explicit Unix-domain bus address, reads the initial color scheme, subscribes
    /// to `SettingChanged`, and spawns the background listener thread.
    pub(crate) fn connect_address(
        addr: &BusAddress,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let mut stream = connect_bus_address(addr).map_err(|err| format!("D-Bus connect failed: {err}"))?;
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        authenticate(&mut stream)?;

        let mut next_serial = 1;
        let initial = match query_portal_color_scheme(&mut stream, &mut next_serial)? {
            PortalQueryOutcome::Present(scheme) => scheme,
            PortalQueryOutcome::Absent(reason) => return Err(reason),
        };

        let mut match_body = Vec::with_capacity(SETTING_CHANGED_MATCH.len() + 8);
        push_string(&mut match_body, SETTING_CHANGED_MATCH);
        let add_match = send_call_and_await_reply(
            &mut stream,
            &mut next_serial,
            &MethodCall {
                dest: DBUS_SERVICE,
                path: DBUS_PATH,
                interface: DBUS_INTERFACE,
                member: "AddMatch",
                signature: "s",
                body: &match_body,
            },
        )?;
        if add_match.msg_type != MSG_TYPE_METHOD_RETURN {
            let err = add_match
                .error_name
                .unwrap_or_else(|| "AddMatch failed".to_owned());
            return Err(format!("D-Bus AddMatch failed: {err}"));
        }

        let (wake_read, wake_thread) =
            UnixStream::pair().map_err(|err| format!("wake socketpair failed: {err}"))?;
        let _ = wake_read.set_nonblocking(true);
        let _ = wake_thread.set_nonblocking(true);

        let (tx, rx) = mpsc::channel();
        let available = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_available = Arc::clone(&available);
        let thread_stop = Arc::clone(&stop);

        let thread = std::thread::Builder::new()
            .name("regia-linux-theme".into())
            .spawn(move || {
                watch_loop(stream, wake_read, tx, wake, thread_available, thread_stop);
            })
            .map_err(|err| format!("cannot spawn Linux theme watcher thread: {err}"))?;

        Ok(Self {
            initial,
            rx,
            available,
            stop,
            wake_thread,
            thread: Some(thread),
        })
    }
}

/// Byte length of one complete D-Bus message at the front of `buf`.
///
/// `Ok(None)` means the buffer does not yet hold the whole message. A declared length past
/// the caps is an error as soon as the 16-byte fixed header is present, so the watcher does
/// not buffer an unbounded body.
fn framed_message_len(buf: &[u8]) -> Result<Option<usize>, String> {
    if buf.len() < 16 {
        return Ok(None);
    }
    let endian = Endian::from_byte(buf[0])?;
    if buf[3] != 1 {
        return Err(format!("unsupported D-Bus protocol version: {}", buf[3]));
    }
    let body_len = endian
        .read_u32(&buf[4..8])
        .ok_or_else(|| "missing body length".to_owned())? as usize;
    let fields_len = endian
        .read_u32(&buf[12..16])
        .ok_or_else(|| "missing fields length".to_owned())? as usize;
    if fields_len > MAX_FIELDS_LEN {
        return Err(format!("D-Bus header fields exceed limit ({fields_len} bytes)"));
    }
    if body_len > MAX_BODY_LEN {
        return Err(format!("D-Bus body exceeds limit ({body_len} bytes)"));
    }
    let padded = fields_len.next_multiple_of(8);
    let total = 16usize
        .checked_add(padded)
        .and_then(|n| n.checked_add(body_len))
        .ok_or_else(|| "D-Bus message length overflow".to_owned())?;
    if buf.len() < total {
        Ok(None)
    } else {
        Ok(Some(total))
    }
}

/// Reads what the nonblocking socket has, at most [`MAX_READS_PER_DRAIN`] times, and returns every
/// complete message. What is left stays in the socket, which then still polls as readable.
///
/// Each read is parsed before the next, so an oversized frame is refused from its header.
/// `WouldBlock` keeps the partial frame in `acc`. `eof` is set when the peer closes; complete
/// messages already buffered are still returned so the last `SettingChanged` is not dropped.
fn read_available(stream: &mut UnixStream, acc: &mut Vec<u8>) -> Result<(Vec<DbusMessage>, bool), String> {
    let mut tmp = [0u8; 8192];
    let mut eof = false;
    let mut messages = Vec::new();
    for _ in 0..MAX_READS_PER_DRAIN {
        match stream.read(&mut tmp) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(n) => {
                acc.extend_from_slice(&tmp[..n]);
                while let Some(len) = framed_message_len(acc)? {
                    messages.push(read_message(&mut &acc[..len])?);
                    acc.drain(..len);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::TimedOut => {
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("D-Bus read failed: {err}")),
        }
    }
    if eof && !acc.is_empty() {
        return Err("D-Bus connection closed mid-message".to_owned());
    }
    Ok((messages, eof))
}

fn watch_loop(
    mut stream: UnixStream,
    mut wake_read: UnixStream,
    tx: mpsc::Sender<PortalColorScheme>,
    wake: Arc<dyn Fn() + Send + Sync>,
    available: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    // The handshake uses a short blocking timeout. The watcher must not: a `read_exact` that
    // times out halfway through a frame was treated as a dead bus and the feed never came back.
    // Nonblocking reads plus `poll` keep a partial frame and still wake on shutdown.
    if let Err(err) = stream.set_nonblocking(true) {
        tracing::debug!(target: "regia_platform", "Linux theme portal socket: {err}");
        available.store(false, Ordering::Release);
        return;
    }
    let _ = stream.set_read_timeout(None);
    let mut acc = Vec::new();
    while !stop.load(Ordering::Acquire) {
        let mut fds = [
            libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` is a valid array of two live pollfd descriptors for its full length.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            available.store(false, Ordering::Release);
            break;
        }
        if fds[1].revents != 0 {
            let mut sink = [0u8; 16];
            let _ = wake_read.read(&mut sink);
            if stop.load(Ordering::Acquire) {
                break;
            }
        }
        // Drain a readable socket before treating an error as fatal, so the last
        // SettingChanged is not dropped. A drain can leave data behind, so a hangup ends the loop
        // when a read reports the end of the stream or an error, which it does once it is empty.
        let stream_revents = fds[0].revents;
        if stream_revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            match read_available(&mut stream, &mut acc) {
                Ok((messages, eof)) => {
                    for msg in messages {
                        if let Some(scheme) = decode_setting_changed(&msg) {
                            if tx.send(scheme).is_err() {
                                available.store(false, Ordering::Release);
                                return;
                            }
                            wake();
                        }
                    }
                    if eof {
                        available.store(false, Ordering::Release);
                        break;
                    }
                }
                Err(_) => {
                    available.store(false, Ordering::Release);
                    break;
                }
            }
        } else if stream_revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            available.store(false, Ordering::Release);
            break;
        }
    }
}

/// Starts the native Linux XDG Desktop Portal Settings feed.
#[cfg(has_window)]
pub(crate) fn start_linux_theme_feed(
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<XdgPortalThemeBackend, String> {
    XdgPortalThemeBackend::connect_default(wake)
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    fn build_header_field_u32(fields: &mut Vec<u8>, code: u8, val: u32) {
        pad_to(fields, 8);
        fields.push(code);
        fields.push(1);
        fields.push(b'u');
        fields.push(0);
        pad_to(fields, 4);
        fields.extend_from_slice(&val.to_le_bytes());
    }

    fn build_method_return(serial: u32, reply_serial: u32, sig: &str, body: &[u8]) -> Vec<u8> {
        let mut fields = Vec::new();
        build_header_field_u32(&mut fields, FIELD_REPLY_SERIAL, reply_serial);
        if !sig.is_empty() {
            push_header_signature(&mut fields, FIELD_SIGNATURE, sig);
        }
        let mut msg = vec![b'l', MSG_TYPE_METHOD_RETURN, 0, 1];
        msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
        msg.extend_from_slice(&serial.to_le_bytes());
        msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        msg.extend_from_slice(&fields);
        pad_to(&mut msg, 8);
        msg.extend_from_slice(body);
        msg
    }

    fn build_error_reply(serial: u32, reply_serial: u32, error_name: &str) -> Vec<u8> {
        let mut fields = Vec::new();
        push_header_string(&mut fields, FIELD_ERROR_NAME, b's', error_name);
        build_header_field_u32(&mut fields, FIELD_REPLY_SERIAL, reply_serial);
        let mut msg = vec![b'l', MSG_TYPE_ERROR, 0, 1];
        msg.extend_from_slice(&0u32.to_le_bytes());
        msg.extend_from_slice(&serial.to_le_bytes());
        msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        msg.extend_from_slice(&fields);
        pad_to(&mut msg, 8);
        msg
    }

    enum VariantValue<'a> {
        U32(u32),
        Str(&'a str),
    }

    fn build_setting_changed_signal(
        serial: u32,
        namespace: &str,
        key: &str,
        value: VariantValue<'_>,
    ) -> Vec<u8> {
        let mut body = Vec::new();
        push_string(&mut body, namespace);
        push_string(&mut body, key);
        match value {
            VariantValue::U32(v) => {
                body.extend_from_slice(&[1, b'u', 0]);
                pad_to(&mut body, 4);
                body.extend_from_slice(&v.to_le_bytes());
            }
            VariantValue::Str(s) => {
                body.extend_from_slice(&[1, b's', 0]);
                push_string(&mut body, s);
            }
        }

        let mut fields = Vec::new();
        push_header_string(&mut fields, FIELD_PATH, b'o', PORTAL_PATH);
        push_header_string(&mut fields, FIELD_INTERFACE, b's', SETTINGS_INTERFACE);
        push_header_string(&mut fields, FIELD_MEMBER, b's', "SettingChanged");
        push_header_signature(&mut fields, FIELD_SIGNATURE, "ssv");

        let mut msg = vec![b'l', MSG_TYPE_SIGNAL, 0, 1];
        msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
        msg.extend_from_slice(&serial.to_le_bytes());
        msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        msg.extend_from_slice(&fields);
        pad_to(&mut msg, 8);
        msg.extend_from_slice(&body);
        msg
    }

    fn variant_u32(val: u32) -> Vec<u8> {
        let mut out = vec![1, b'u', 0, 0];
        out.extend_from_slice(&val.to_le_bytes());
        out
    }

    fn nested_variant_u32(val: u32) -> Vec<u8> {
        let mut out = vec![1, b'v', 0, 1, b'u', 0, 0, 0];
        out.extend_from_slice(&val.to_le_bytes());
        out
    }

    fn server_handshake(reader: &mut BufReader<UnixStream>, writer: &mut UnixStream) -> bool {
        let mut nul = [0u8; 1];
        if reader.read_exact(&mut nul).is_err() {
            return false;
        }
        let mut line = String::new();
        loop {
            line.clear();
            if std::io::BufRead::read_line(reader, &mut line).unwrap_or(0) == 0 {
                return false;
            }
            if line.starts_with("AUTH ") {
                let _ = writer.write_all(b"OK 0123456789abcdef0123456789abcdef\r\n");
                let _ = writer.flush();
            } else if line.starts_with("BEGIN") {
                return true;
            }
        }
    }

    fn read_client_call_serial_and_member(reader: &mut impl Read) -> Option<(u32, String)> {
        let mut fixed = [0u8; 16];
        reader.read_exact(&mut fixed).ok()?;
        let body_len = u32::from_le_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]) as usize;
        let serial = u32::from_le_bytes([fixed[8], fixed[9], fixed[10], fixed[11]]);
        let fields_len = u32::from_le_bytes([fixed[12], fixed[13], fixed[14], fixed[15]]) as usize;
        let padded = fields_len.next_multiple_of(8);
        let mut rest = vec![0u8; padded + body_len];
        reader.read_exact(&mut rest).ok()?;
        let fields = &rest[..fields_len];
        let mut pos = 0;
        let mut member = String::new();
        while pos < fields.len() {
            pos = pos.next_multiple_of(8);
            if pos >= fields.len() {
                break;
            }
            let code = fields[pos];
            pos += 1;
            let sig = read_dbus_sig(fields, &mut pos)?;
            match sig {
                "o" | "s" => {
                    let val = read_dbus_str(fields, Endian::Little, &mut pos)?;
                    if code == FIELD_MEMBER {
                        member = val.to_owned();
                    }
                }
                "g" => {
                    let _ = read_dbus_sig(fields, &mut pos)?;
                }
                "u" => {
                    pos = pos.next_multiple_of(4) + 4;
                }
                _ => break,
            }
        }
        Some((serial, member))
    }

    #[test]
    fn kib_linux_theme_feed_parses_session_bus_addresses_and_fallbacks() {
        assert_eq!(
            parse_bus_addresses(Some("unix:path=/run/user/1000/bus,guid=deadbeef"), None),
            vec![BusAddress::Path(PathBuf::from("/run/user/1000/bus"))]
        );
        assert_eq!(
            parse_bus_addresses(Some("unix:path=/tmp/my%20dir/bus"), None),
            vec![BusAddress::Path(PathBuf::from("/tmp/my dir/bus"))]
        );
        assert_eq!(
            parse_bus_addresses(
                Some("tcp:host=127.0.0.1,port=9999;unix:abstract=/tmp/dbus-abc,guid=1"),
                None
            ),
            vec![BusAddress::Abstract(b"/tmp/dbus-abc".to_vec())]
        );
        assert_eq!(
            parse_bus_addresses(Some("unix:runtime=yes"), Some("/run/user/1000")),
            vec![BusAddress::Path(PathBuf::from("/run/user/1000/bus"))]
        );
        assert_eq!(
            parse_bus_addresses(None, Some("/run/user/1000")),
            vec![BusAddress::Path(PathBuf::from("/run/user/1000/bus"))]
        );
        assert!(parse_bus_addresses(None, None).is_empty());
        assert!(parse_bus_addresses(Some("tcp:host=localhost,port=1234"), Some("/run/user/1000")).is_empty());
    }

    fn push_empty_unix_fds(fields: &mut Vec<u8>) {
        pad_to(fields, 8);
        fields.push(9);
        fields.push(2);
        fields.push(b'a');
        fields.push(b'u');
        fields.push(0);
        pad_to(fields, 4);
        fields.extend_from_slice(&0u32.to_le_bytes());
    }

    #[test]
    fn kib_linux_theme_feed_unix_fds_header_keeps_reply_serial() {
        let mut fields = Vec::new();
        push_empty_unix_fds(&mut fields);
        build_header_field_u32(&mut fields, FIELD_REPLY_SERIAL, 7);
        push_header_signature(&mut fields, FIELD_SIGNATURE, "v");
        let body = variant_u32(1);
        let mut msg = vec![b'l', MSG_TYPE_METHOD_RETURN, 0, 1];
        msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
        msg.extend_from_slice(&1u32.to_le_bytes());
        msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        msg.extend_from_slice(&fields);
        pad_to(&mut msg, 8);
        msg.extend_from_slice(&body);
        let decoded = read_message(&mut msg.as_slice()).expect("unix fds header");
        assert_eq!(decoded.reply_serial, Some(7));
        assert_eq!(
            decode_color_scheme_reply(&decoded),
            Some(PortalColorScheme::PreferDark)
        );
    }

    #[test]
    fn kib_linux_theme_feed_unix_fds_uint32_keeps_reply_serial() {
        // D-Bus header field UNIX_FDS is code 9 and type UINT32: the count of
        // file descriptors, not an array. It often precedes the reply serial.
        let mut fields = Vec::new();
        build_header_field_u32(&mut fields, 9, 0);
        build_header_field_u32(&mut fields, FIELD_REPLY_SERIAL, 7);
        push_header_signature(&mut fields, FIELD_SIGNATURE, "v");
        let body = variant_u32(1);
        let mut msg = vec![b'l', MSG_TYPE_METHOD_RETURN, 0, 1];
        msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
        msg.extend_from_slice(&1u32.to_le_bytes());
        msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        msg.extend_from_slice(&fields);
        pad_to(&mut msg, 8);
        msg.extend_from_slice(&body);
        let decoded = read_message(&mut msg.as_slice()).expect("unix fds uint32 header");
        assert_eq!(decoded.reply_serial, Some(7));
        assert_eq!(
            decode_color_scheme_reply(&decoded),
            Some(PortalColorScheme::PreferDark)
        );
    }

    #[test]
    fn an_oversized_frame_is_refused_before_its_body_is_buffered() {
        let (mut reader, mut writer) = UnixStream::pair().expect("socketpair");
        reader.set_nonblocking(true).expect("nonblocking");
        let mut frame = vec![b'l', MSG_TYPE_SIGNAL, 0, 1];
        frame.extend_from_slice(&(MAX_BODY_LEN as u32 + 1).to_le_bytes());
        frame.extend_from_slice(&1u32.to_le_bytes());
        frame.extend_from_slice(&0u32.to_le_bytes());
        frame.resize(16 + (64 << 10), 0);
        writer.write_all(&frame).expect("header and part of the body");
        let mut acc = Vec::new();
        assert!(read_available(&mut reader, &mut acc).is_err());
        assert!(acc.len() <= 8192, "{} bytes buffered", acc.len());
    }

    #[test]
    fn one_drain_of_a_busy_socket_is_bounded_and_loses_nothing() {
        const COUNT: u32 = 100;
        let (mut reader, mut writer) = UnixStream::pair().expect("socketpair");
        reader.set_nonblocking(true).expect("nonblocking");
        let body = vec![0u8; 1000];
        let stream: Vec<u8> = (1..=COUNT)
            .flat_map(|serial| build_method_return(serial, serial, "", &body))
            .collect();
        // It fits the socket buffer, so the first drain finds all of it.
        writer.write_all(&stream).expect("write");
        drop(writer);
        let mut acc = Vec::new();
        let (mut messages, eof) = read_available(&mut reader, &mut acc).expect("first drain");
        assert!(!eof, "one drain took the whole stream");
        assert!(messages.len() < COUNT as usize);
        for _ in 0..COUNT {
            let (more, eof) = read_available(&mut reader, &mut acc).expect("next drain");
            messages.extend(more);
            if eof {
                break;
            }
        }
        let serials: Vec<_> = messages.iter().filter_map(|m| m.reply_serial).collect();
        assert_eq!(serials, (1..=COUNT).collect::<Vec<_>>());
    }

    #[test]
    fn kib_linux_theme_feed_split_socket_read_keeps_the_frame() {
        let body = variant_u32(2);
        let msg = build_method_return(1, 4, "v", &body);
        let (mut reader, mut writer) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        reader.set_nonblocking(true).expect("nonblocking");
        writer.write_all(&msg[..8]).expect("partial write");
        let mut acc = Vec::new();
        let (messages, eof) = read_available(&mut reader, &mut acc).expect("partial read stays open");
        assert!(messages.is_empty());
        assert!(!eof);
        assert_eq!(acc.len(), 8);
        writer.write_all(&msg[8..]).expect("rest");
        let (messages, eof) = read_available(&mut reader, &mut acc).expect("complete frame");
        assert!(!eof);
        assert!(acc.is_empty());
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].reply_serial, Some(4));
        assert_eq!(
            decode_color_scheme_reply(&messages[0]),
            Some(PortalColorScheme::PreferLight)
        );
    }

    #[cfg(has_window)]
    #[test]
    fn kib_linux_theme_feed_bus_override_does_not_touch_process_env() {
        let before = std::env::var_os("DBUS_SESSION_BUS_ADDRESS");
        set_session_bus_override(Some("unix:path=/tmp/regia-theme-feed-override".to_owned()));
        let during = std::env::var_os("DBUS_SESSION_BUS_ADDRESS");
        let addrs = env_bus_addresses();
        set_session_bus_override(None);
        assert_eq!(before, during);
        assert_eq!(
            addrs,
            vec![BusAddress::Path(PathBuf::from("/tmp/regia-theme-feed-override"))]
        );
    }

    #[test]
    fn kib_linux_theme_feed_decodes_v2_v1_big_endian_and_rejects_malformed() {
        // v2 ReadOne: v(u=1)
        let v2_msg =
            read_message(&mut build_method_return(1, 1, "v", &variant_u32(1)).as_slice()).expect("decode v2");
        assert_eq!(
            decode_color_scheme_reply(&v2_msg),
            Some(PortalColorScheme::PreferDark)
        );

        // v1 Read: v(v(u=2))
        let v1_msg = read_message(&mut build_method_return(2, 1, "v", &nested_variant_u32(2)).as_slice())
            .expect("decode v1");
        assert_eq!(
            decode_color_scheme_reply(&v1_msg),
            Some(PortalColorScheme::PreferLight)
        );

        // Wrong variant type ("s") -> None (clean refusal)
        let mut wrong_variant = vec![1, b's', 0];
        push_string(&mut wrong_variant, "dark");
        let bad_type = read_message(&mut build_method_return(3, 1, "v", &wrong_variant).as_slice())
            .expect("decode wrong variant");
        assert_eq!(decode_color_scheme_reply(&bad_type), None);

        // Invalid color-scheme value (99) -> None
        let bad_val = read_message(&mut build_method_return(4, 1, "v", &variant_u32(99)).as_slice())
            .expect("decode invalid value");
        assert_eq!(decode_color_scheme_reply(&bad_val), None);

        // Big-endian v(u=2)
        let mut be_body = vec![1, b'u', 0, 0];
        be_body.extend_from_slice(&2u32.to_be_bytes());
        let be_msg = DbusMessage {
            endian: Endian::Big,
            msg_type: MSG_TYPE_METHOD_RETURN,
            path: None,
            interface: None,
            member: None,
            error_name: None,
            reply_serial: Some(1),
            body: be_body,
        };
        assert_eq!(
            decode_color_scheme_reply(&be_msg),
            Some(PortalColorScheme::PreferLight)
        );

        // Unsupported protocol version and oversized body are rejected cleanly
        let mut bad_ver = [0u8; 16];
        bad_ver[0] = b'l';
        bad_ver[3] = 2;
        assert!(read_message(&mut bad_ver.as_slice()).is_err());

        let mut huge_body = [0u8; 16];
        huge_body[0] = b'l';
        huge_body[3] = 1;
        huge_body[4..8].copy_from_slice(&((MAX_BODY_LEN as u32) + 1).to_le_bytes());
        assert!(read_message(&mut huge_body.as_slice()).is_err());

        // Unrelated namespace/key ignored in SettingChanged
        let other = read_message(
            &mut build_setting_changed_signal(5, APPEARANCE_NAMESPACE, "accent-color", VariantValue::U32(1))
                .as_slice(),
        )
        .expect("decode unrelated signal");
        assert_eq!(decode_setting_changed(&other), None);
    }

    #[test]
    fn kib_linux_theme_feed_live_portal_v2_delivers_initial_and_signals() {
        let dir = regia_test_utils::unique_temp_dir("kib-linux-theme-feed-live-v2");
        let sock_path = dir.join("bus");
        let listener = UnixListener::bind(&sock_path).expect("bind fake bus");
        let (cmd_tx, cmd_rx) = mpsc::channel::<Option<Vec<u8>>>();

        let server = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let mut writer = stream.try_clone().expect("clone");
            let mut reader = BufReader::new(stream);
            if !server_handshake(&mut reader, &mut writer) {
                return;
            }
            for serial in 10u32..13 {
                let Some((call_serial, member)) = read_client_call_serial_and_member(&mut reader) else {
                    return;
                };
                match member.as_str() {
                    "Hello" => {
                        let mut body = Vec::new();
                        push_string(&mut body, ":1.7");
                        let _ = writer.write_all(&build_method_return(serial, call_serial, "s", &body));
                    }
                    "ReadOne" => {
                        let _ = writer.write_all(&build_method_return(
                            serial,
                            call_serial,
                            "v",
                            &variant_u32(1), // PreferDark
                        ));
                    }
                    "AddMatch" => {
                        let _ = writer.write_all(&build_method_return(serial, call_serial, "", &[]));
                    }
                    _ => return,
                }
                let _ = writer.flush();
            }
            while let Ok(Some(bytes)) = cmd_rx.recv() {
                if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                    break;
                }
            }
        });

        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_count_cb = Arc::clone(&wake_count);
        let wake = Arc::new(move || {
            wake_count_cb.fetch_add(1, Ordering::AcqRel);
            let _ = wake_tx.send(());
        });

        let mut backend = XdgPortalThemeBackend::connect_address(&BusAddress::Path(sock_path), wake)
            .expect("connect fake v2 portal");
        assert!(backend.is_available());
        assert_eq!(backend.initial(), Some(PortalColorScheme::PreferDark));

        // Unrelated setting signal followed by live PreferLight (2)
        cmd_tx
            .send(Some(build_setting_changed_signal(
                100,
                APPEARANCE_NAMESPACE,
                "accent-color",
                VariantValue::Str("blue"),
            )))
            .expect("send unrelated");
        cmd_tx
            .send(Some(build_setting_changed_signal(
                101,
                APPEARANCE_NAMESPACE,
                COLOR_SCHEME_KEY,
                VariantValue::U32(2),
            )))
            .expect("send light");
        wake_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("wake for light");
        assert_eq!(backend.poll_changes(), vec![PortalColorScheme::PreferLight]);

        // Live NoPreference (0) then PreferDark (1)
        cmd_tx
            .send(Some(build_setting_changed_signal(
                102,
                APPEARANCE_NAMESPACE,
                COLOR_SCHEME_KEY,
                VariantValue::U32(0),
            )))
            .expect("send no-pref");
        wake_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("wake for no-pref");
        assert_eq!(backend.poll_changes(), vec![PortalColorScheme::NoPreference]);

        cmd_tx
            .send(Some(build_setting_changed_signal(
                103,
                APPEARANCE_NAMESPACE,
                COLOR_SCHEME_KEY,
                VariantValue::U32(1),
            )))
            .expect("send dark");
        wake_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("wake for dark");
        assert_eq!(backend.poll_changes(), vec![PortalColorScheme::PreferDark]);
        assert!(wake_count.load(Ordering::Acquire) >= 3);

        drop(backend);
        let _ = cmd_tx.send(None);
        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kib_linux_theme_feed_portal_v1_read_fallback_works() {
        let dir = regia_test_utils::unique_temp_dir("kib-linux-theme-feed-v1");
        let sock_path = dir.join("bus");
        let listener = UnixListener::bind(&sock_path).expect("bind fake bus");
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let server = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let mut writer = stream.try_clone().expect("clone");
            let mut reader = BufReader::new(stream);
            if !server_handshake(&mut reader, &mut writer) {
                return;
            }
            for serial in 20u32..24 {
                let Some((call_serial, member)) = read_client_call_serial_and_member(&mut reader) else {
                    return;
                };
                match member.as_str() {
                    "Hello" => {
                        let mut body = Vec::new();
                        push_string(&mut body, ":1.8");
                        let _ = writer.write_all(&build_method_return(serial, call_serial, "s", &body));
                    }
                    "ReadOne" => {
                        let _ =
                            writer.write_all(&build_error_reply(serial, call_serial, ERROR_UNKNOWN_METHOD));
                    }
                    "Read" => {
                        let _ = writer.write_all(&build_method_return(
                            serial,
                            call_serial,
                            "v",
                            &nested_variant_u32(2), // PreferLight double-wrapped
                        ));
                    }
                    "AddMatch" => {
                        let _ = writer.write_all(&build_method_return(serial, call_serial, "", &[]));
                    }
                    _ => return,
                }
                let _ = writer.flush();
            }
            let _ = done_rx.recv();
        });

        let backend = XdgPortalThemeBackend::connect_address(&BusAddress::Path(sock_path), Arc::new(|| {}))
            .expect("v1 Read fallback connects");
        assert_eq!(backend.initial(), Some(PortalColorScheme::PreferLight));
        assert!(backend.is_available());

        drop(backend);
        let _ = done_tx.send(());
        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kib_linux_theme_feed_absent_portal_errors_cleanly() {
        let dir = regia_test_utils::unique_temp_dir("kib-linux-theme-feed-absent");
        // 1. Missing socket path fails cleanly.
        let missing = dir.join("missing-bus");
        assert!(XdgPortalThemeBackend::connect_address(&BusAddress::Path(missing), Arc::new(|| {})).is_err());

        // 2. Running bus without org.freedesktop.portal.Desktop returns ServiceUnknown -> Err.
        let sock_path = dir.join("bus");
        let listener = UnixListener::bind(&sock_path).expect("bind fake bus");
        let server = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let mut writer = stream.try_clone().expect("clone");
            let mut reader = BufReader::new(stream);
            if !server_handshake(&mut reader, &mut writer) {
                return;
            }
            for serial in 30u32..32 {
                let Some((call_serial, member)) = read_client_call_serial_and_member(&mut reader) else {
                    return;
                };
                match member.as_str() {
                    "Hello" => {
                        let mut body = Vec::new();
                        push_string(&mut body, ":1.9");
                        let _ = writer.write_all(&build_method_return(serial, call_serial, "s", &body));
                    }
                    "ReadOne" => {
                        let _ = writer.write_all(&build_error_reply(
                            serial,
                            call_serial,
                            "org.freedesktop.DBus.Error.ServiceUnknown",
                        ));
                    }
                    _ => return,
                }
                let _ = writer.flush();
            }
        });

        let err = XdgPortalThemeBackend::connect_address(&BusAddress::Path(sock_path), Arc::new(|| {}))
            .err()
            .expect("absent portal must error");
        assert!(err.contains("ServiceUnknown"), "unexpected error: {err}");
        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kib_linux_theme_feed_bus_disconnect_marks_backend_unavailable() {
        let dir = regia_test_utils::unique_temp_dir("kib-linux-theme-feed-disconnect");
        let sock_path = dir.join("bus");
        let listener = UnixListener::bind(&sock_path).expect("bind fake bus");
        let (close_tx, close_rx) = mpsc::channel::<()>();

        let server = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let mut writer = stream.try_clone().expect("clone");
            let mut reader = BufReader::new(stream);
            if !server_handshake(&mut reader, &mut writer) {
                return;
            }
            for serial in 40u32..43 {
                let Some((call_serial, member)) = read_client_call_serial_and_member(&mut reader) else {
                    return;
                };
                match member.as_str() {
                    "Hello" => {
                        let mut body = Vec::new();
                        push_string(&mut body, ":1.10");
                        let _ = writer.write_all(&build_method_return(serial, call_serial, "s", &body));
                    }
                    "ReadOne" => {
                        let _ =
                            writer.write_all(&build_method_return(serial, call_serial, "v", &variant_u32(2)));
                    }
                    "AddMatch" => {
                        let _ = writer.write_all(&build_method_return(serial, call_serial, "", &[]));
                    }
                    _ => return,
                }
                let _ = writer.flush();
            }
            let _ = close_rx.recv();
            // Dropping reader and writer closes the socket cleanly.
        });

        let backend = XdgPortalThemeBackend::connect_address(&BusAddress::Path(sock_path), Arc::new(|| {}))
            .expect("connect fake portal");
        assert!(backend.is_available());
        assert_eq!(backend.initial(), Some(PortalColorScheme::PreferLight));

        close_tx.send(()).expect("signal server close");
        server.join().expect("server thread");

        // Wait deterministically for the watcher thread to observe EOF and exit.
        let mut backend = backend;
        if let Some(thread) = backend.thread.take() {
            thread.join().expect("watcher exited on EOF");
        }
        assert!(!backend.is_available());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
