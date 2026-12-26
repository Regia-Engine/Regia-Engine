// SPDX-License-Identifier: MPL-2.0
//! The dev transport between the editor and a game it launched on an Android device (ADR-8472).
//!
//! An Android launch (`crate::launch`, target `android`) starts the app with one intent string
//! extra, `regia_framework::dev_launch::EXTRA`, holding the launch's options
//! (`regia_framework::dev_launch::DevLaunch`): the start level and application arguments of the
//! launch profile, and the agent transport: a device loopback port ([`device_port`](crate::device_transport::device_port)) and a one-time
//! token ([`new_launch_token`](crate::device_transport::new_launch_token)) the editor makes for this launch. A dev build's agent server binds
//! that port with that token. Once the app runs, the editor forwards a host port to it
//! (`adb -s <serial> forward tcp:0 tcp:<port>`, [`forward_args`](crate::device_transport::forward_args), [`parse_forward_port`](crate::device_transport::parse_forward_port)) and
//! writes a host endpoint (`ws://127.0.0.1:<host port>`) and the token into the launch's own agent
//! directory ([`write_host_endpoint`](crate::device_transport::write_host_endpoint), `crate::launch::agent_dir_in`). Everything that reaches a
//! standalone launch through that directory then reaches the device: the asset pusher
//! (`assets.push`, ADR-7836) and the remote Outliner and Inspector (`crate::remote_world`, source
//! `device`). Stop removes the forward ([`remove_forward_args`](crate::device_transport::remove_forward_args)) and the directory.
//!
//! Nothing listens on the editor host's network: the forward binds host loopback only, the token
//! never leaves the editor, adb and the app, and a shipping build ignores the extra.

use std::net::SocketAddr;
use std::path::Path;

use regia_framework::dev_launch::{self, DevLaunch, DevLaunchError};

/// The first device port a launch's agent server binds; launch `id` uses
/// `DEVICE_PORT_BASE + id % DEVICE_PORT_SPAN` (a relaunch moves off a port a dying app may hold).
pub const DEVICE_PORT_BASE: u16 = 47_800;

/// How many device ports launches cycle through.
pub const DEVICE_PORT_SPAN: u16 = 100;

/// The device loopback port launch `id`'s game binds for its agent server.
#[must_use]
pub fn device_port(id: u32) -> u16 {
    // `id % SPAN` is below 100, so the cast cannot truncate.
    DEVICE_PORT_BASE + (id % u32::from(DEVICE_PORT_SPAN)) as u16
}

/// A new one-time agent token for a launch: 64 lowercase hex digits from two random v4 UUIDs (the
/// agent server's own token shape), so it passes `regia_framework::dev_launch::check_token`.
#[must_use]
pub fn new_launch_token() -> String {
    regia_agent::endpoint::new_token()
}

/// The `adb -s <serial>` arguments that start `component` with `launch`'s options: `shell am start
/// -n <component>` (`-S` for a remote-cache launch), plus `--es <EXTRA> <value>` when the launch
/// carries any option. The value is one
/// word of `0-9`, `a-z` and `.`, so the device shell (which `adb shell` joins the arguments for)
/// needs no quoting.
///
/// # Errors
///
/// The options do not encode (`DevLaunch::encode`).
pub fn am_start_args(component: &str, launch: &DevLaunch) -> Result<Vec<String>, DevLaunchError> {
    let mut args: Vec<String> = ["shell", "am", "start", "-n", component]
        .into_iter()
        .map(str::to_owned)
        .collect();
    if launch.remote_assets.is_some() {
        // The runtime reads the capability at startup. A singleTask activity already running
        // would receive a new intent without rebuilding its asset server.
        args.insert(3, "-S".into());
    }
    if !launch.is_empty() {
        args.extend(["--es".to_owned(), dev_launch::EXTRA.to_owned(), launch.encode()?]);
    }
    Ok(args)
}

/// `adb -s <serial>` arguments that print the device's TCP socket tables (`/proc/net/tcp` and
/// `/proc/net/tcp6`; the `shell` user reads both). [`listening_ports`] parses what they print
/// (ADR-10244).
#[must_use]
pub fn listening_probe_args() -> Vec<String> {
    ["shell", "cat", "/proc/net/tcp", "/proc/net/tcp6"]
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// The local ports of every listening socket (state `0A`) in `/proc/net/tcp` or `/proc/net/tcp6`
/// text, whatever address it is bound to: a listener on any address of a port keeps the game's
/// loopback bind off it. Header and malformed lines are skipped.
#[must_use]
pub fn listening_ports(proc_net: &str) -> std::collections::BTreeSet<u16> {
    proc_net
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let local = fields.nth(1)?;
            let state = fields.nth(1)?;
            if state != "0A" {
                return None;
            }
            let (_, port) = local.rsplit_once(':')?;
            u16::from_str_radix(port, 16).ok()
        })
        .collect()
}

/// The first device port of the launch span, starting at `preferred` and wrapping inside
/// `DEVICE_PORT_BASE .. DEVICE_PORT_BASE + DEVICE_PORT_SPAN`, that no socket in `listening`
/// holds; `None` when every port of the span is taken (ADR-10244: a port another app or an
/// earlier launch still holds no longer leaves the launch without its agent transport).
#[must_use]
pub fn free_device_port(preferred: u16, listening: &std::collections::BTreeSet<u16>) -> Option<u16> {
    let start = preferred
        .checked_sub(DEVICE_PORT_BASE)
        .map_or(0, |offset| offset % DEVICE_PORT_SPAN);
    (0..DEVICE_PORT_SPAN)
        .map(|step| DEVICE_PORT_BASE + (start + step) % DEVICE_PORT_SPAN)
        .find(|port| !listening.contains(port))
}

/// `adb -s <serial>` arguments that forward a free host loopback port to `device_port` (adb prints
/// the host port it chose).
#[must_use]
pub fn forward_args(device_port: u16) -> Vec<String> {
    vec!["forward".into(), "tcp:0".into(), format!("tcp:{device_port}")]
}

/// `adb -s <serial>` arguments that remove the forward of `host_port`.
#[must_use]
pub fn remove_forward_args(host_port: u16) -> Vec<String> {
    vec!["forward".into(), "--remove".into(), format!("tcp:{host_port}")]
}

/// The host port `adb forward tcp:0 …` printed (its first non-empty line, a decimal port).
#[must_use]
pub fn parse_forward_port(stdout: &str) -> Option<u16> {
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
}

/// Writes the device game's endpoint as the editor host sees it into the launch's agent directory
/// `dir`: `ws://127.0.0.1:<host_port>` (the forward), the app's pid on the device, and the token
/// file. The pusher and the remote panels read it like a standalone game's own endpoint.
///
/// # Errors
///
/// The directory or a file cannot be written.
pub fn write_host_endpoint(
    dir: &Path,
    host_port: u16,
    device_pid: u32,
    app_id: &str,
    token: &str,
) -> std::io::Result<()> {
    regia_agent::endpoint::prepare_dir(dir)?;
    let endpoint = regia_agent::protocol::Endpoint {
        url: format!("ws://127.0.0.1:{host_port}"),
        pid: device_pid,
        protocol: regia_agent::protocol::PROTOCOL_VERSION.into(),
        token_file: dir.join("token").display().to_string(),
        app: format!("android:{app_id}"),
    };
    regia_agent::endpoint::write(dir, &endpoint, token)
}

/// The file of a launch's agent directory that holds an iOS device app's address and token.
/// `endpoint.json` names only loopback addresses, so a LAN address has its own file.
const LAN_ENDPOINT: &str = "lan_endpoint.json";

/// The size limit of [`LAN_ENDPOINT`].
const LAN_ENDPOINT_MAX: u64 = 4 * 1024;

/// Writes the LAN address of a device app's agent listener and the launch token into the launch's
/// agent directory, readable by the owner only.
///
/// # Errors
///
/// The directory or the file cannot be written.
pub fn write_lan_endpoint(dir: &Path, addr: SocketAddr, token: &str) -> std::io::Result<()> {
    regia_agent::endpoint::prepare_dir(dir)?;
    let text = serde_json::json!({ "addr": addr.to_string(), "token": token }).to_string();
    regia_agent::endpoint::write_owner_only(dir, LAN_ENDPOINT, text.as_bytes())
}

/// The address and token [`write_lan_endpoint`] wrote; `None` when the directory holds none. The
/// caller connects with `Client::connect_remote`, which refuses an address outside private ranges.
///
/// # Errors
///
/// The file is not a regular file, is too large or is malformed. The error never quotes it.
pub fn read_lan_endpoint(dir: &Path) -> std::io::Result<Option<(SocketAddr, String)>> {
    let bytes = match regia_core::project_path::read_regular_capped(&dir.join(LAN_ENDPOINT), LAN_ENDPOINT_MAX)
    {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let parsed = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|value| {
            let addr = value["addr"].as_str()?.parse().ok()?;
            Some((addr, value["token"].as_str()?.to_owned()))
        });
    parsed.map(Some).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{LAN_ENDPOINT} is malformed"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_framework::dev_launch::DevAgent;

    #[test]
    fn kib_ios_package_metadata_lan_endpoint_round_trips_and_refuses_damage() {
        let root = regia_test_utils::TempDir::new("kib-ios-lan-endpoint");
        let dir = root.path().join("agent");
        assert!(read_lan_endpoint(&dir).expect("absent is no error").is_none());
        let addr: SocketAddr = "192.168.77.5:47901".parse().expect("address");
        write_lan_endpoint(&dir, addr, "launch-token").expect("writes");
        assert_eq!(
            read_lan_endpoint(&dir).expect("reads"),
            Some((addr, "launch-token".to_owned()))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(dir.join(LAN_ENDPOINT))
                .expect("file")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "the token is owner-only");
        }
        for damaged in ["", "{}", r#"{"addr":"phone.local:1","token":"secret"}"#] {
            std::fs::write(dir.join(LAN_ENDPOINT), damaged).expect("damage");
            let error = read_lan_endpoint(&dir).expect_err("damaged");
            assert!(!error.to_string().contains("secret"), "{error}");
        }
        std::fs::write(dir.join(LAN_ENDPOINT), vec![b' '; 5000]).expect("large");
        assert!(read_lan_endpoint(&dir).is_err(), "over the limit");
    }

    #[test]
    fn a_remote_cache_launch_starts_a_fresh_process_for_its_capability() {
        let launch = DevLaunch {
            remote_assets: Some(DevAgent {
                port: 47812,
                token: new_launch_token(),
                host: None,
            }),
            ..Default::default()
        };
        let args = am_start_args("dev.regia.test/.RegiaActivity", &launch).expect("encodes");
        assert_eq!(
            &args[..6],
            [
                "shell",
                "am",
                "start",
                "-S",
                "-n",
                "dev.regia.test/.RegiaActivity"
            ]
        );
    }

    #[test]
    fn am_start_carries_the_options_as_one_plain_extra() {
        let token = new_launch_token();
        assert!(dev_launch::check_token(&token).is_ok(), "{token}");
        let launch = DevLaunch {
            start_level: Some("levels/b.level.ron".into()),
            args: vec!["--seed".into(), "7 8; reboot".into()],
            agent: Some(DevAgent {
                port: device_port(3),
                token: token.clone(),
                host: None,
            }),
            remote_assets: None,
        };
        let args = am_start_args("com.example.game/.RegiaActivity", &launch).expect("encodes");
        assert_eq!(
            args[..7],
            [
                "shell",
                "am",
                "start",
                "-n",
                "com.example.game/.RegiaActivity",
                "--es",
                "regia.dev_launch"
            ]
        );
        assert_eq!(args.len(), 8);
        // Every argument is one shell word: nothing for the device shell to split or expand.
        for arg in &args {
            assert!(
                arg.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b)),
                "{arg}"
            );
        }
        assert_eq!(DevLaunch::decode(&args[7]), Ok(launch));
        // No options, no extra: a plain launch is the old command.
        assert_eq!(
            am_start_args("a.b/.RegiaActivity", &DevLaunch::default()).expect("plain"),
            ["shell", "am", "start", "-n", "a.b/.RegiaActivity"]
        );
        // A bad token never reaches the device.
        let bad = DevLaunch {
            agent: Some(DevAgent {
                port: device_port(1),
                token: "guessable".into(),
                host: None,
            }),
            ..DevLaunch::default()
        };
        assert_eq!(
            am_start_args("a.b/.RegiaActivity", &bad).map_err(|e| e.code()),
            Err("dev_launch_bad_token")
        );
    }

    #[test]
    fn forward_ports_parse_and_device_ports_cycle() {
        assert_eq!(parse_forward_port("41234\n"), Some(41234));
        assert_eq!(parse_forward_port("\n  5555  \n"), Some(5555));
        assert_eq!(parse_forward_port(""), None);
        assert_eq!(parse_forward_port("error: no devices\n"), None);
        assert_eq!(parse_forward_port("0\n"), None);
        assert_eq!(device_port(0), DEVICE_PORT_BASE);
        assert_eq!(device_port(1), DEVICE_PORT_BASE + 1);
        assert_eq!(device_port(u32::from(DEVICE_PORT_SPAN) + 2), DEVICE_PORT_BASE + 2);
        assert!(device_port(u32::MAX) < DEVICE_PORT_BASE + DEVICE_PORT_SPAN);
        assert_eq!(forward_args(47_801), ["forward", "tcp:0", "tcp:47801"]);
        assert_eq!(remove_forward_args(41_234), ["forward", "--remove", "tcp:41234"]);
    }

    /// ADR-10244 (KI-PL-008): `/proc/net/tcp{,6}` as the TEST Pixel 9 Pro (Android 17) prints it
    /// to `adb shell` (the header, one IPv4-mapped loopback listener on 17331, plus synthetic rows:
    /// a listener on 47801, an established socket on 47802 and a TIME_WAIT on 47803).
    #[test]
    fn listening_ports_come_from_the_device_socket_tables() {
        let tables = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0100007F:BAB9 00000000:0000 0A 00000000:00000000 00:00000000 00000000 10200        0 1 1 0 100 0 0 10 0\n\
   1: 0100007F:BABA 0100007F:9C40 01 00000000:00000000 00:00000000 00000000 10200        0 2 1 0 20 4 30 10 -1\n\
   2: 0100007F:BABB 0100007F:9C41 06 00000000:00000000 03:00000F9C 00000000     0        0 0 3 0\n\
  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0000000000000000FFFF00000100007F:43B3 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000 10200        0 698581 1 0000000000000000 100 0 0 10 0\n\
garbage\n";
        let listening = listening_ports(tables);
        assert_eq!(listening.into_iter().collect::<Vec<_>>(), [17_331, 47_801]);
        assert_eq!(listening_ports(""), std::collections::BTreeSet::new());
        assert_eq!(
            listening_probe_args(),
            ["shell", "cat", "/proc/net/tcp", "/proc/net/tcp6"]
        );
    }

    /// ADR-10244 (KI-PL-008): a taken device port moves the launch to the next free port of the
    /// span, wrapping at its end; a full span has none.
    #[test]
    fn a_taken_device_port_moves_to_the_next_free_one_in_the_span() {
        let taken = |ports: &[u16]| ports.iter().copied().collect::<std::collections::BTreeSet<u16>>();
        assert_eq!(free_device_port(47_801, &taken(&[])), Some(47_801));
        assert_eq!(free_device_port(47_801, &taken(&[47_801])), Some(47_802));
        assert_eq!(
            free_device_port(47_801, &taken(&[47_801, 47_802, 1234])),
            Some(47_803)
        );
        let last = DEVICE_PORT_BASE + DEVICE_PORT_SPAN - 1;
        assert_eq!(free_device_port(last, &taken(&[last])), Some(DEVICE_PORT_BASE));
        let full: std::collections::BTreeSet<u16> =
            (DEVICE_PORT_BASE..DEVICE_PORT_BASE + DEVICE_PORT_SPAN).collect();
        assert_eq!(free_device_port(47_850, &full), None);
        // A port outside the span starts at the span's base.
        assert_eq!(free_device_port(80, &taken(&[])), Some(DEVICE_PORT_BASE));
    }

    #[test]
    fn the_host_endpoint_reads_back_as_a_loopback_endpoint() {
        let dir = regia_test_utils::unique_temp_dir("device_transport_endpoint").join("agent-1");
        let token = new_launch_token();
        write_host_endpoint(&dir, 41_234, 4321, "com.example.game", &token).expect("written");
        let (endpoint, read) = regia_agent::endpoint::read(&dir).expect("reads");
        assert_eq!(endpoint.url, "ws://127.0.0.1:41234");
        assert_eq!(endpoint.pid, 4321);
        assert_eq!(endpoint.app, "android:com.example.game");
        assert_eq!(read, token);
        let _ = std::fs::remove_dir_all(dir.parent().expect("parent"));
    }
}
