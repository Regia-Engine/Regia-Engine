// SPDX-License-Identifier: MPL-2.0
//! Physical evdev-key input over the public Wayland virtual-keyboard protocol (ADR-12145).
#![allow(unsafe_code)] // ADR-12145: SCM_RIGHTS in the existing platform syscall seam only.

use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::Path,
    time::{Duration, Instant},
};

const KEYMAP: &str = "xkb_keymap {\nxkb_keycodes { include \"evdev+aliases(qwerty)\" };\nxkb_types { include \"complete\" };\nxkb_compatibility { include \"complete\" };\nxkb_symbols { include \"pc+us+inet(evdev)\" };\n};\n\0";
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn word(bytes: &[u8], offset: usize) -> io::Result<u32> {
    let b = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| invalid("short Wayland word"))?;
    Ok(u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
}
fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|n| n.to_ne_bytes()).collect()
}
fn message(id: u32, opcode: u16, payload: &[u8]) -> io::Result<Vec<u8>> {
    let len = u16::try_from(payload.len() + 8).map_err(|_| invalid("Wayland message too large"))?;
    if !len.is_multiple_of(4) {
        return Err(invalid("unaligned Wayland message"));
    }
    let mut bytes = words(&[id, (u32::from(len) << 16) | u32::from(opcode)]);
    bytes.extend_from_slice(payload);
    Ok(bytes)
}
fn read_message(stream: &mut UnixStream) -> io::Result<(u32, u16, Vec<u8>)> {
    let mut header = [0_u8; 8];
    stream.read_exact(&mut header)?;
    let id = word(&header, 0)?;
    let packed = word(&header, 4)?;
    let len = (packed >> 16) as usize;
    if len < 8 || !len.is_multiple_of(4) {
        return Err(invalid("invalid Wayland message size"));
    }
    let mut payload = vec![0; len - 8];
    stream.read_exact(&mut payload)?;
    Ok((id, packed as u16, payload))
}
fn registry_bind(name: u32, interface: &str, id: u32) -> Vec<u8> {
    let mut payload = words(&[name, interface.len() as u32 + 1]);
    payload.extend_from_slice(interface.as_bytes());
    payload.push(0);
    while !payload.len().is_multiple_of(4) {
        payload.push(0);
    }
    payload.extend(words(&[1, id]));
    payload
}

/// A persistent keyboard whose protocol key numbers are actual Linux evdev codes.
/// Closing it destroys only this virtual device; it never opens `/dev/input` or a real seat device.
/// The compositor must provide `zwp_virtual_keyboard_manager_v1` and an evdev XKB include database.
pub struct WaylandPhysicalKeyboard {
    stream: UnixStream,
    next_id: u32,
    held: BTreeSet<u32>,
    locked: u32,
    start: Instant,
    ready: bool,
}
impl WaylandPhysicalKeyboard {
    /// Connect to a specified compositor socket and create a standard US evdev virtual keyboard.
    /// `keymap_file` must be a new path in the caller's private session directory.
    /// Reads/writes have two-second timeouts and every handshake has an event-count cap.
    ///
    /// # Errors
    /// IO/protocol errors, an existing keymap file, or an absent virtual-keyboard manager/seat.
    pub fn connect(socket: &Path, keymap_file: &Path) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(keymap_file)?;
        file.write_all(KEYMAP.as_bytes())?;
        drop(file);
        let file = File::open(keymap_file)?;
        let stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        Self::from_stream(stream, &file)
    }
    fn from_stream(stream: UnixStream, keymap: &File) -> io::Result<Self> {
        let mut out = Self {
            stream,
            next_id: 7,
            held: BTreeSet::new(),
            locked: 0,
            start: Instant::now(),
            ready: false,
        };
        out.send(1, 1, &words(&[2]))?; // wl_display.get_registry
        out.send(1, 0, &words(&[3]))?; // wl_display.sync
        let (mut seat, mut manager) = (None, None);
        let mut complete = false;
        for _ in 0..4096 {
            let (id, opcode, payload) = read_message(&mut out.stream)?;
            if id == 1 && opcode == 0 {
                return Err(invalid("Wayland display error"));
            }
            if id == 3 && opcode == 0 {
                complete = true;
                break;
            }
            if id != 2 || opcode != 0 {
                continue;
            }
            let name = word(&payload, 0)?;
            let len = word(&payload, 4)? as usize;
            if len == 0 {
                return Err(invalid("empty registry interface"));
            }
            let end = 8_usize
                .checked_add(len)
                .ok_or_else(|| invalid("registry length overflow"))?;
            let text = payload
                .get(8..end)
                .filter(|s| s.last() == Some(&0))
                .ok_or_else(|| invalid("invalid registry string"))?;
            let version = word(&payload, 8 + len.div_ceil(4) * 4)?;
            if version == 0 {
                continue;
            }
            match &text[..text.len() - 1] {
                b"wl_seat" => seat = Some(name),
                b"zwp_virtual_keyboard_manager_v1" => manager = Some(name),
                _ => {}
            }
        }
        if !complete {
            return Err(invalid("Wayland registry event budget exceeded"));
        }
        let seat = seat.ok_or_else(|| invalid("no Wayland seat"))?;
        let manager = manager.ok_or_else(|| invalid("no virtual keyboard protocol"))?;
        out.send(2, 0, &registry_bind(seat, "wl_seat", 4))?;
        out.send(
            2,
            0,
            &registry_bind(manager, "zwp_virtual_keyboard_manager_v1", 5),
        )?;
        out.send(5, 0, &words(&[4, 6]))?; // manager.create_virtual_keyboard
        let bytes = message(6, 0, &words(&[1, KEYMAP.len() as u32]))?;
        send_fd(&mut out.stream, &bytes, keymap)?;
        out.sync()?;
        out.ready = true;
        Ok(out)
    }
    fn send(&mut self, id: u32, opcode: u16, payload: &[u8]) -> io::Result<()> {
        self.stream.write_all(&message(id, opcode, payload)?)
    }
    fn sync(&mut self) -> io::Result<()> {
        let callback = self.next_id;
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| invalid("Wayland object id overflow"))?;
        self.send(1, 0, &words(&[callback]))?;
        for _ in 0..4096 {
            let (id, opcode, _) = read_message(&mut self.stream)?;
            if id == 1 && opcode == 0 {
                return Err(invalid("Wayland display error"));
            }
            if id == callback && opcode == 0 {
                return Ok(());
            }
        }
        Err(invalid("Wayland roundtrip event budget exceeded"))
    }
    /// Emit one physical key edge and wait for the compositor to process it.
    /// Repeated down/up requests do nothing. Modifiers are derived from the held evdev keys.
    ///
    /// # Errors
    /// Codes outside 1..=255, IO/protocol errors or a failed roundtrip.
    pub fn key(&mut self, code: u32, down: bool) -> io::Result<()> {
        if !(1..=255).contains(&code) {
            return Err(invalid("physical key code must be 1..255"));
        }
        if self.held.contains(&code) == down {
            return Ok(());
        }
        let _span = tracing::info_span!("wayland.physical_key", code, down).entered();
        let time = self.start.elapsed().as_millis() as u32;
        self.send(6, 1, &words(&[time, code, u32::from(down)]))?;
        if down {
            self.held.insert(code);
        } else {
            self.held.remove(&code);
        }
        if down && code == 58 {
            self.locked ^= 2;
        }
        if down && code == 69 {
            self.locked ^= 16;
        }
        let any = |codes: &[u32]| codes.iter().any(|c| self.held.contains(c));
        let depressed = u32::from(any(&[42, 54]))
            | (u32::from(any(&[29, 97])) << 2)
            | (u32::from(any(&[56, 100])) << 3)
            | (u32::from(any(&[125, 126])) << 6);
        self.send(6, 2, &words(&[depressed, 0, self.locked, 0]))?;
        self.sync()
    }
}
impl Drop for WaylandPhysicalKeyboard {
    fn drop(&mut self) {
        if !self.ready {
            return;
        }
        for code in self.held.clone() {
            let _ = self.send(6, 1, &words(&[0, code, 0]));
        }
        let _ = self.send(6, 2, &words(&[0, 0, 0, 0]));
        // Closing the socket destroys this virtual keyboard even after a failed transport.
    }
}

fn send_fd(stream: &mut UnixStream, bytes: &[u8], file: &File) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // SAFETY: CMSG_SPACE only computes the aligned storage size for one descriptor.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(&fd) as u32) } as usize;
    let mut control = vec![0_usize; space.div_ceil(std::mem::size_of::<usize>())];
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    let msg = libc::msghdr {
        msg_name: std::ptr::null_mut(),
        msg_namelen: 0,
        msg_iov: &mut iov,
        msg_iovlen: 1,
        msg_control: control.as_mut_ptr().cast(),
        msg_controllen: space,
        msg_flags: 0,
    };
    // SAFETY: the aligned, zeroed control allocation has CMSG_SPACE(sizeof(fd)) bytes. The
    // first header and descriptor fit that allocation; file/socket and all buffers stay alive
    // for sendmsg, which reads (never mutates) the borrowed payload and transfers a duplicate fd.
    let sent = unsafe {
        let header = libc::CMSG_FIRSTHDR(&msg);
        if header.is_null() {
            return Err(invalid("ancillary buffer too small"));
        }
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(&fd) as u32) as usize;
        libc::CMSG_DATA(header).cast::<i32>().write_unaligned(fd);
        libc::sendmsg(stream.as_raw_fd(), &msg, libc::MSG_NOSIGNAL)
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    if sent == 0 {
        return Err(io::Error::from(io::ErrorKind::WriteZero));
    }
    stream.write_all(&bytes[sent as usize..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::FromRawFd;

    fn receive_keymap(stream: &mut UnixStream) -> File {
        let mut bytes = [0_u8; 16];
        let mut control = [0_usize; 8];
        let mut iov = libc::iovec {
            iov_base: bytes.as_mut_ptr().cast(),
            iov_len: bytes.len(),
        };
        let mut msg = libc::msghdr {
            msg_name: std::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: &mut iov,
            msg_iovlen: 1,
            msg_control: control.as_mut_ptr().cast(),
            msg_controllen: std::mem::size_of_val(&control),
            msg_flags: 0,
        };
        // SAFETY: byte/control/iovec storage is writable, aligned and live throughout recvmsg.
        // MSG_CMSG_CLOEXEC makes the received descriptor close-on-exec; no pointers escape.
        let n = unsafe {
            libc::recvmsg(
                stream.as_raw_fd(),
                &mut msg,
                libc::MSG_WAITALL | libc::MSG_CMSG_CLOEXEC,
            )
        };
        assert_eq!(n, 16);
        assert_eq!(word(&bytes, 0).expect("id"), 6);
        assert_eq!(word(&bytes, 4).expect("header"), 16 << 16);
        assert_eq!(word(&bytes, 8).expect("format"), 1);
        assert_eq!(word(&bytes, 12).expect("size"), KEYMAP.len() as u32);
        assert_eq!(msg.msg_flags & libc::MSG_CTRUNC, 0);
        // SAFETY: recvmsg filled an aligned ancillary buffer without truncation. We validate
        // the first header's kind and length before reading its one received descriptor.
        let fd = unsafe {
            let h = libc::CMSG_FIRSTHDR(&msg);
            assert!(!h.is_null());
            assert_eq!((*h).cmsg_level, libc::SOL_SOCKET);
            assert_eq!((*h).cmsg_type, libc::SCM_RIGHTS);
            assert!((*h).cmsg_len >= libc::CMSG_LEN(std::mem::size_of::<i32>() as u32) as usize);
            libc::CMSG_DATA(h).cast::<i32>().read_unaligned()
        };
        assert!(fd >= 0);
        // SAFETY: SCM_RIGHTS returned a fresh owned descriptor; exactly this File closes it.
        unsafe { File::from_raw_fd(fd) }
    }
    fn acknowledge(stream: &mut UnixStream, callback: u32) {
        let (id, op, payload) = read_message(stream).expect("sync request");
        assert_eq!((id, op), (1, 0));
        assert_eq!(word(&payload, 0).expect("callback"), callback);
        stream
            .write_all(&message(callback, 0, &words(&[0])).expect("done"))
            .expect("ack");
    }
    #[test]
    fn socket_protocol_sends_real_evdev_edges_modifiers_and_a_readable_keymap_fd() {
        let dir = regia_test_utils::unique_temp_dir("wayland-physical-keyboard");
        let path = dir.join("keymap.xkb");
        std::fs::write(&path, KEYMAP).expect("keymap");
        let file = File::open(&path).expect("file");
        let (client, mut server) = UnixStream::pair().expect("pair");
        let task = std::thread::spawn(move || {
            assert_eq!(read_message(&mut server).expect("registry").0, 1);
            let (id, op, payload) = read_message(&mut server).expect("sync");
            assert_eq!((id, op), (1, 0));
            assert_eq!(word(&payload, 0).expect("callback"), 3);
            for (name, interface) in [(10, "wl_seat"), (11, "zwp_virtual_keyboard_manager_v1")] {
                let mut payload = registry_bind(name, interface, 0);
                payload.truncate(payload.len() - 4);
                server
                    .write_all(&message(2, 0, &payload).expect("global"))
                    .expect("write");
            }
            server
                .write_all(&message(3, 0, &words(&[0])).expect("done"))
                .expect("write");
            for _ in 0..2 {
                let (id, op, _) = read_message(&mut server).expect("bind");
                assert_eq!((id, op), (2, 0));
            }
            let (id, op, payload) = read_message(&mut server).expect("create keyboard");
            assert_eq!((id, op), (5, 0));
            assert_eq!(payload, words(&[4, 6]));
            let mut keymap = receive_keymap(&mut server);
            let mut text = String::new();
            keymap.read_to_string(&mut text).expect("received fd readable");
            assert_eq!(text, KEYMAP);
            acknowledge(&mut server, 7);
            for (callback, code, state, mask) in
                [(8, 17, 1, 0), (9, 42, 1, 1), (10, 42, 0, 0), (11, 17, 0, 0)]
            {
                let (id, op, payload) = read_message(&mut server).expect("edge");
                assert_eq!((id, op), (6, 1));
                assert_eq!(word(&payload, 4).expect("physical code"), code);
                assert_eq!(word(&payload, 8).expect("state"), state);
                let (id, op, payload) = read_message(&mut server).expect("modifiers");
                assert_eq!((id, op), (6, 2));
                assert_eq!(word(&payload, 0).expect("mask"), mask);
                acknowledge(&mut server, callback);
            }
        });
        let mut keyboard = WaylandPhysicalKeyboard::from_stream(client, &file).expect("keyboard");
        assert!(keyboard.key(0, true).is_err());
        keyboard.key(17, true).expect("physical W down");
        keyboard.key(17, true).expect("duplicate ignored");
        keyboard.key(42, true).expect("shift down");
        keyboard.key(42, false).expect("shift up");
        keyboard.key(17, false).expect("W up");
        drop(keyboard);
        task.join().expect("server");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
    #[test]
    fn malformed_wire_headers_are_refused() {
        for len in [0_u32, 4, 9] {
            let (mut a, mut b) = UnixStream::pair().expect("pair");
            a.write_all(&words(&[2, len << 16])).expect("header");
            assert!(read_message(&mut b).is_err());
        }
    }
}
