// SPDX-License-Identifier: MPL-2.0
//! Minimal local Chrome DevTools client for network emulation. RFC 6455 framing, original code.
//! The peer is a private Chromium child, never an untrusted remote WebSocket server.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;

pub(super) struct Chrome {
    child: Child,
    socket: TcpStream,
    profile: PathBuf,
    next: u32,
    session: Option<String>,
    events: Vec<Value>,
}

impl Drop for Chrome {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

impl Chrome {
    pub(super) fn launch(binary: &Path) -> Self {
        Self::launch_with(binary, &[])
    }

    pub(super) fn launch_with(binary: &Path, flags: &[&str]) -> Self {
        let profile = super::temp_dir("pwa-cdp");
        let mut child = Command::new(binary)
            .args([
                "--headless",
                "--no-sandbox",
                "--disable-dev-shm-usage",
                "--no-first-run",
                "--remote-debugging-port=0",
                "--use-gl=angle",
                "--use-angle=swiftshader",
                "--enable-unsafe-swiftshader",
                "--ignore-gpu-blocklist",
                "about:blank",
            ])
            .args(flags)
            .arg(format!("--user-data-dir={}", profile.display()))
            .env_remove("VK_ICD_FILENAMES")
            .env_remove("VK_DRIVER_FILES")
            .env_remove("VK_LOADER_DRIVERS_SELECT")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start Chrome");
        let stderr = child.stderr.take().expect("stderr");
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Some(url) = line.strip_prefix("DevTools listening on ") {
                    let _ = sender.send(url.to_owned());
                }
            }
        });
        let url = match receiver.recv_timeout(super::WATCHDOG) {
            Ok(url) => url,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("Chrome DevTools startup: {e}");
            }
        };
        let (address, path) = url
            .strip_prefix("ws://")
            .expect("local websocket URL")
            .split_once('/')
            .expect("path");
        let mut socket = TcpStream::connect(address).expect("connect DevTools");
        socket.set_read_timeout(Some(super::WATCHDOG)).expect("watchdog");
        socket.set_write_timeout(Some(super::WATCHDOG)).expect("watchdog");
        write!(socket, "GET /{path} HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: cmVnaWEtdmlld2VyLXB3YQ==\r\nSec-WebSocket-Version: 13\r\n\r\n").expect("handshake");
        let mut header = Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            socket.read_exact(&mut byte).expect("upgrade response");
            header.push(byte[0]);
            assert!(header.len() < 16384, "upgrade header cap");
        }
        assert!(
            header.starts_with(b"HTTP/1.1 101"),
            "{}",
            String::from_utf8_lossy(&header)
        );
        let mut chrome = Self {
            child,
            socket,
            profile,
            next: 0,
            session: None,
            events: Vec::new(),
        };
        let target = chrome.call("Target.createTarget", json!({"url":"about:blank"}))["targetId"].clone();
        let session = chrome.call("Target.attachToTarget", json!({"targetId":target,"flatten":true}));
        chrome.session = Some(session["sessionId"].as_str().expect("session").to_owned());
        chrome.call("Page.enable", json!({}));
        chrome.call("Network.enable", json!({}));
        chrome
    }

    fn send(&mut self, value: &Value) {
        let bytes = serde_json::to_vec(value).expect("command JSON");
        let mut frame = vec![0x81];
        match bytes.len() {
            n if n < 126 => frame.push(0x80 | n as u8),
            n if n <= u16::MAX as usize => {
                frame.push(0xfe);
                frame.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                frame.push(0xff);
                frame.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        let mask = [17, 29, 43, 71];
        frame.extend_from_slice(&mask);
        frame.extend(bytes.iter().enumerate().map(|(i, b)| b ^ mask[i & 3]));
        self.socket.write_all(&frame).expect("send DevTools command");
    }

    fn receive(&mut self) -> Value {
        let mut message = Vec::new();
        loop {
            let mut head = [0; 2];
            self.socket.read_exact(&mut head).expect("DevTools frame");
            let len = payload_length(&mut self.socket, head[1] & 127);
            assert_eq!(head[1] & 128, 0, "server frames are unmasked");
            assert!(len < 64 * 1024 * 1024, "DevTools frame cap");
            assert!(matches!(head[0] & 15, 0 | 1), "unexpected DevTools opcode");
            let offset = message.len();
            message.resize(offset + len as usize, 0);
            self.socket
                .read_exact(&mut message[offset..])
                .expect("DevTools body");
            if head[0] & 128 != 0 {
                return serde_json::from_slice(&message).expect("DevTools JSON");
            }
        }
    }

    pub(super) fn call(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let mut command = json!({"id":self.next,"method":method,"params":params});
        if let Some(session) = &self.session {
            command["sessionId"] = json!(session);
        }
        self.send(&command);
        loop {
            let result = self.receive();
            if result["id"].as_u64() == Some(u64::from(self.next)) {
                assert!(result.get("error").is_none(), "{method}: {result}");
                return result["result"].clone();
            }
            self.events.push(result);
        }
    }

    pub(super) fn navigate(&mut self, url: &str) {
        self.events.clear();
        self.call("Page.navigate", json!({"url":url}));
        self.loaded();
    }

    pub(super) fn loaded(&mut self) {
        loop {
            if let Some(index) = self
                .events
                .iter()
                .position(|event| event["method"] == "Page.loadEventFired")
            {
                self.events.remove(index);
                return;
            }
            let event = self.receive();
            self.events.push(event);
        }
    }

    pub(super) fn eval(&mut self, expression: &str) -> Value {
        let result = self.call(
            "Runtime.evaluate",
            json!({"expression":expression,"awaitPromise":true,"returnByValue":true}),
        );
        assert!(result.get("exceptionDetails").is_none(), "{result}");
        result["result"]["value"].clone()
    }

    pub(super) fn events_clear_for_reload(&mut self) {
        self.events.clear();
    }

    pub(super) fn offline(&mut self, offline: bool) {
        self.call(
            "Network.emulateNetworkConditions",
            json!({"offline":offline,"latency":0,"downloadThroughput":-1,"uploadThroughput":-1}),
        );
    }
}

fn payload_length(reader: &mut impl Read, tag: u8) -> u64 {
    match tag {
        126 => {
            let mut bytes = [0; 2];
            reader.read_exact(&mut bytes).expect("16-bit frame length");
            u64::from(u16::from_be_bytes(bytes))
        }
        127 => {
            let mut bytes = [0; 8];
            reader.read_exact(&mut bytes).expect("64-bit frame length");
            u64::from_be_bytes(bytes)
        }
        short => u64::from(short),
    }
}

#[cfg(test)]
mod tests {
    use super::payload_length;
    use std::io::Cursor;

    #[test]
    fn extended_length_127_does_not_consume_the_payload_as_another_length() {
        let mut bytes = Cursor::new([0, 127, 0x42]);
        assert_eq!(payload_length(&mut bytes, 126), 127);
        assert_eq!(bytes.position(), 2);
        let mut bytes = Cursor::new([0, 0, 0, 0, 0, 0, 1, 0, 0x42]);
        assert_eq!(payload_length(&mut bytes, 127), 256);
        assert_eq!(bytes.position(), 8);
        assert_eq!(payload_length(&mut bytes, 125), 125);
        assert_eq!(bytes.position(), 8);
    }
}
