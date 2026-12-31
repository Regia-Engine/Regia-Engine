// SPDX-License-Identifier: MPL-2.0
//! The standalone relay binary (`regia-relay`) as an operator runs it: a spawned process, a config
//! file, UDP sockets on both sides and the status lines it prints.
//!
//! Every wait is a bounded poll. None of the checks compares a duration with a budget.

use std::io::{BufRead, BufReader, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use regia_net::relay::{
    RelayReply, encode_allocate, encode_lookup, encode_register, encode_register_with_cookie,
};
use regia_net::{DatagramSocket as _, UdpTransport};
use regia_test_utils::unique_temp_dir;
use serde_json::Value;

const POLL: Duration = Duration::from_millis(10);
const POLLS: usize = 3_000;
/// Polls between two sends of one request, so a datagram lost on loopback cannot fail a test.
const RESEND_EVERY: usize = 50;

/// The relay executable Cargo built for this test run.
fn relay_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_regia-relay"))
}

/// A running server binary with its stdout read line by line on a thread.
struct Server {
    child: Child,
    lines: Receiver<String>,
}

impl Server {
    fn spawn(exe: &Path, dir: &Path, args: &[&str]) -> Self {
        let mut child = Command::new(exe)
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the server binary");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    /// The first stdout line `pick` accepts.
    fn line<T>(&mut self, what: &str, mut pick: impl FnMut(&str) -> Option<T>) -> T {
        let mut seen = Vec::new();
        for _ in 0..POLLS {
            while let Ok(line) = self.lines.try_recv() {
                if let Some(found) = pick(&line) {
                    return found;
                }
                seen.push(line);
            }
            std::thread::sleep(POLL);
        }
        panic!("no {what} on stdout; saw {seen:#?}");
    }

    /// The first `--status-json` line `pick` accepts. Every line has to be a JSON object.
    fn status(&mut self, what: &str, pick: impl Fn(&Value) -> bool) -> Value {
        self.line(what, |line| {
            let value: Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("stdout holds JSON lines only: {line:?} ({e})"));
            assert!(value.is_object(), "{line}");
            pick(&value).then_some(value)
        })
    }

    /// The address in the `listening` status line.
    fn listen_addr(&mut self) -> SocketAddr {
        let value = self.status("listening line", |v| v["state"] == "listening");
        value["listen"]
            .as_str()
            .and_then(|a| a.parse().ok())
            .unwrap_or_else(|| panic!("`listen` is a socket address: {value}"))
    }

    #[cfg(unix)]
    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .args([name, &self.child.id().to_string()])
            .status()
            .expect("run kill");
        assert!(status.success());
    }

    /// Sends SIGTERM until the process ends: two signals between two loop turns count as one.
    /// Returns its exit code.
    #[cfg(unix)]
    fn stop(&mut self) -> Option<i32> {
        for poll in 0..POLLS {
            if let Some(status) = self.child.try_wait().expect("read the exit status") {
                return status.code();
            }
            if poll % RESEND_EVERY == 0 {
                self.signal("-TERM");
            }
            std::thread::sleep(POLL);
        }
        panic!("the server binary did not stop");
    }

    /// What the process wrote to stderr. Blocks until it ends.
    fn stderr(&mut self) -> String {
        let mut text = String::new();
        let mut pipe = self.child.stderr.take().expect("piped stderr");
        pipe.read_to_string(&mut text).expect("read stderr");
        text
    }

    /// Waits for the process to end by itself. Returns its exit code.
    fn exit_code(&mut self) -> Option<i32> {
        for _ in 0..POLLS {
            if let Some(status) = self.child.try_wait().expect("read the exit status") {
                return status.code();
            }
            std::thread::sleep(POLL);
        }
        panic!("the server binary did not exit");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs the relay to its end. Returns the exit code and stderr.
fn run_relay(dir: &Path, args: &[&str]) -> (Option<i32>, String) {
    let mut server = Server::spawn(&relay_exe(), dir, args);
    let code = server.exit_code();
    (code, server.stderr())
}

/// A relay on a free loopback port, with JSON status lines every second.
fn start_relay(tag: &str, config: &str) -> (Server, SocketAddr) {
    let dir = unique_temp_dir(tag);
    std::fs::write(dir.join("regia-relay.toml"), config).expect("write the config");
    let mut server = Server::spawn(
        &relay_exe(),
        &dir,
        &[
            "--config",
            "regia-relay.toml",
            "--bind",
            "127.0.0.1:0",
            "--status-every",
            "1",
            "--status-json",
        ],
    );
    let addr = server.listen_addr();
    (server, addr)
}

fn client_socket() -> UdpTransport {
    UdpTransport::bind("127.0.0.1:0".parse().expect("loopback")).expect("bind a client socket")
}

/// Sends `request` to `relay` until `pick` accepts a reply.
fn ask<T>(
    socket: &mut UdpTransport,
    relay: SocketAddr,
    request: &[u8],
    what: &str,
    mut pick: impl FnMut(RelayReply) -> Option<T>,
) -> T {
    let mut buf = [0u8; 2048];
    for poll in 0..POLLS {
        if poll % RESEND_EVERY == 0 {
            let _ = socket.send_to(request, relay);
        }
        while let Ok(Some((n, from))) = socket.recv_from(&mut buf) {
            if from != relay {
                continue;
            }
            if let Ok(Some(reply)) = RelayReply::decode(&buf[..n])
                && let Some(found) = pick(reply)
            {
                return found;
            }
        }
        std::thread::sleep(POLL);
    }
    panic!("no {what} from {relay}");
}

/// Sends `bytes` from `from` to `to` until `at` reads them. Returns the sender's address as seen.
fn carry(from: &mut UdpTransport, to: SocketAddr, at: &mut UdpTransport, bytes: &[u8]) -> SocketAddr {
    let mut buf = [0u8; 2048];
    for poll in 0..POLLS {
        if poll % RESEND_EVERY == 0 {
            let _ = from.send_to(bytes, to);
        }
        while let Ok(Some((n, seen))) = at.recv_from(&mut buf) {
            if &buf[..n] == bytes {
                return seen;
            }
        }
        std::thread::sleep(POLL);
    }
    panic!("{bytes:?} did not arrive through {to}");
}

/// Registers a host, gives a client an allocation toward it, and moves bytes both ways.
fn carry_a_session(relay: SocketAddr) {
    let (mut host, mut client) = (client_socket(), client_socket());

    let cookie = ask(
        &mut host,
        relay,
        &encode_register(3600, b"token").expect("register"),
        "register challenge",
        |reply| match reply {
            RelayReply::RegisterChallenge(cookie) => Some(cookie),
            _ => None,
        },
    );
    let code = ask(
        &mut host,
        relay,
        &encode_register_with_cookie(3600, b"token", &cookie).expect("register"),
        "join code",
        |reply| match reply {
            RelayReply::JoinCode(code) => Some(code),
            _ => None,
        },
    );
    let (host_addr, bind_key) = ask(
        &mut client,
        relay,
        &encode_lookup(&code).expect("a join code the relay made"),
        "host info",
        |reply| match reply {
            RelayReply::HostInfo { addr, bind_key, .. } => Some((addr, bind_key)),
            _ => None,
        },
    );
    let client_key = [7u8; 16];
    let cookie = ask(
        &mut client,
        relay,
        &encode_allocate(host_addr, &bind_key, &client_key, None),
        "allocation challenge",
        |reply| match reply {
            RelayReply::Challenge(cookie) => Some(cookie),
            _ => None,
        },
    );
    let port = ask(
        &mut client,
        relay,
        &encode_allocate(host_addr, &bind_key, &client_key, Some(&cookie)),
        "allocation",
        |reply| match reply {
            RelayReply::Allocated { port, .. } => Some(port),
            _ => None,
        },
    );

    let through = SocketAddr::new(relay.ip(), port);
    let seen = carry(&mut client, through, &mut host, b"to the host");
    assert_eq!(seen, through, "the host sees the allocation, not the client");
    let seen = carry(&mut host, through, &mut client, b"to the client");
    assert_eq!(seen, through, "the client sees the allocation, not the host");
}

#[test]
fn relay_binary_carries_a_session() {
    let (mut server, relay) = start_relay("relay-session", "format_version = 4\n");
    carry_a_session(relay);
    let status = server.status("status with the allocation", |v| {
        v["relay"]["allocations"] == 1 && v["relay"]["forwarded"].as_u64() >= Some(2)
    });
    assert_eq!(status["state"], "serving", "{status}");
    assert_eq!(status["relay"]["lobbies"], 1, "{status}");
}

#[test]
fn relay_binary_rejects_a_bad_config() {
    let dir = unique_temp_dir("relay-bad-config");
    let config = dir.join("regia-relay.toml");

    std::fs::write(
        &config,
        "format_version = 4\n[relay]\nport = 0\nallocation_cap = 0\nbind = \"nowhere\"\n",
    )
    .expect("write the config");
    let (code, stderr) = run_relay(&dir, &["--config", "regia-relay.toml"]);
    assert_eq!(code, Some(2), "{stderr}");
    for field in [
        "relay.port: expected",
        "relay.allocation_cap: expected",
        "relay.bind: expected",
    ] {
        assert!(stderr.contains(field), "`{field}` is named: {stderr}");
    }

    std::fs::write(&config, "format_version = 4\n[relay]\nprot = 7812\n").expect("write the config");
    let (code, stderr) = run_relay(&dir, &["--config", "regia-relay.toml"]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("relay.prot"), "an unknown key is named: {stderr}");

    let (code, stderr) = run_relay(&dir, &["--config", "missing.toml"]);
    assert_eq!(
        code,
        Some(2),
        "a named file that is missing is an error: {stderr}"
    );
    assert!(stderr.contains("missing.toml"), "{stderr}");
}

/// A taken port is its own exit code, so a service manager can tell it from a bad file.
#[test]
fn relay_binary_reports_a_taken_port() {
    let holder = client_socket();
    let taken = holder.local_addr().expect("bound address").to_string();
    let dir = unique_temp_dir("relay-taken-port");
    let (code, stderr) = run_relay(&dir, &["--bind", &taken]);
    assert_eq!(code, Some(3), "{stderr}");
    assert!(stderr.contains("relay.bind: expected"), "{stderr}");
}

/// The limiter holds two seconds of its rate per source address. A burst far over that gets a
/// bounded number of answers, and the refused rest is counted.
#[test]
fn relay_enforces_the_per_address_rate() {
    const SENT: u64 = 200;
    let (mut server, relay) = start_relay(
        "relay-rate",
        "format_version = 4\n[relay]\nper_address_per_sec = 1\n",
    );
    let mut socket = client_socket();
    let request = encode_register(3600, b"token").expect("register");
    for _ in 0..SENT {
        let _ = socket.send_to(&request, relay);
    }
    let status = server.status("refused requests", |v| {
        v["relay"]["rate_limited"].as_u64() > Some(0)
    });
    assert_eq!(status["relay"]["lobbies"], 0, "{status}");
    let (mut buf, mut answers) = ([0u8; 2048], 0u64);
    while let Ok(Some(_)) = socket.recv_from(&mut buf) {
        answers += 1;
    }
    assert!(answers < SENT / 2, "{answers} of {SENT} requests were answered");

    // One rate per process: with no limit the same burst is refused nowhere.
    let (mut open, open_addr) = start_relay(
        "relay-no-rate",
        "format_version = 4\n[relay]\nper_address_per_sec = 0\n",
    );
    for _ in 0..SENT {
        let _ = socket.send_to(&request, open_addr);
    }
    carry_a_session(open_addr);
    let status = open.status("a status after the session", |v| v["relay"]["allocations"] == 1);
    assert_eq!(status["relay"]["rate_limited"], 0, "{status}");
}

#[cfg(unix)]
#[test]
fn relay_stops_cleanly_on_a_signal() {
    for signal in ["-TERM", "-INT"] {
        let (mut server, _) = start_relay("relay-signal", "format_version = 4\n");
        server.signal(signal);
        let stopped = server.status("stopped line", |v| v["state"] == "stopped");
        assert!(
            stopped["relay"].is_object(),
            "the last line carries the totals: {stopped}"
        );
        assert_eq!(server.exit_code(), Some(0), "{signal}");
    }
}

/// With an allocation open the first signal starts the drain and the second ends it.
#[cfg(unix)]
#[test]
fn relay_drains_an_open_allocation_until_a_second_signal() {
    let (mut server, relay) = start_relay("relay-drain", "format_version = 4\n");
    carry_a_session(relay);
    server.signal("-TERM");
    let draining = server.status("draining line", |v| v["state"] == "draining");
    assert_eq!(draining["relay"]["allocations"], 1, "{draining}");
    assert_eq!(server.stop(), Some(0));
}

/// The hub keeps its config keys, its `listening` line and its relay.
#[test]
fn hub_with_relay_still_works() {
    let dir = unique_temp_dir("hub-with-relay");
    // The hub names both ports itself and refuses 0, so take two free ones and release them.
    let (hub_socket, relay_socket) = (client_socket(), client_socket());
    let hub_port = hub_socket.local_addr().expect("bound address").port();
    let port = relay_socket.local_addr().expect("bound address").port();
    drop((hub_socket, relay_socket));
    std::fs::write(
        dir.join("hub.toml"),
        format!(
            "format_version = 4\nbind = \"127.0.0.1\"\nport = {hub_port}\n\n[status]\nenabled = false\n\n\
             [relay]\nenabled = true\nbind = \"127.0.0.1\"\nport = {port}\n"
        ),
    )
    .expect("write hub.toml");
    let mut hub = Server::spawn(
        Path::new(env!("CARGO_BIN_EXE_regia-lobby-hub")),
        &dir,
        // Without this flag the hub would create a key in the home directory.
        &["--config", "hub.toml", "--key-file", "hub.key"],
    );
    let relay = SocketAddr::from(([127, 0, 0, 1], port));
    carry_a_session(relay);
    #[cfg(unix)]
    assert_eq!(hub.stop(), Some(0));
    #[cfg(not(unix))]
    hub.child.kill().expect("end the hub");
    let stderr = hub.stderr();
    assert!(
        stderr.contains(&format!(
            "regia-lobby-hub listening on 127.0.0.1:{hub_port}, relay on {relay}, key hub.key, 0 bans"
        )),
        "{stderr}"
    );
}
