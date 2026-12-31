// SPDX-License-Identifier: MPL-2.0
//! What `regia-lobby-hub` and `regia-relay` share (ADR-16839): opening a relay from the `[relay]`
//! section of `hub.toml`, the loop that polls it, the drain, and the exit codes.
//!
//! The section type is the hub's own ([`HubRelayFile`]), so there is one schema for both files.

use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use regia_net::lobby::hub::{HUB_RELAY_DRAIN_MS, HubDocument, HubFieldError, HubProcess, HubRelayFile};
use regia_net::relay::{RelayConfig, RelayServer, RelayStatus};
use regia_net::server_host::signals::HostSignals;
use regia_net::{DatagramSocket, UdpTransport};

/// The config file `regia-relay` reads when `--config` is not given.
pub const RELAY_CONFIG_FILE: &str = "regia-relay.toml";

/// The sample `regia-relay.toml` a server package ships. Its port is not the hub's own
/// `relay.port`, so both units run on one machine without an edit.
pub const SAMPLE_RELAY_TOML: &str = "\
# Standalone relay (regia-relay). The [relay] section is the one hub.toml has.
format_version = 4

[relay]
bind = \"0.0.0.0\"
# The relay inside regia-lobby-hub uses 7812, so this one takes the next port.
port = 7813
# Allocations at a time. Each one is a UDP port the system picks, open to the internet.
allocation_cap = 256
# Control requests per second one source address may send (0 = no limit).
per_address_per_sec = 128
";

/// Milliseconds between two [`Served::update`] calls, and the longest [`Served::wait`].
const TICK_MS: u32 = 2;

/// Why a server binary stopped before it served.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerStop {
    /// The command line or the config file is wrong: exit code 2.
    Config(String),
    /// A port could not be bound: exit code 3.
    Bind(String),
}

impl ServerStop {
    /// Prints the message to stderr and returns the exit code.
    #[must_use]
    pub fn report(self) -> ExitCode {
        let (message, code) = match self {
            Self::Config(message) => (message, 2),
            Self::Bind(message) => (message, 3),
        };
        eprintln!("{message}");
        ExitCode::from(code)
    }
}

impl From<HubFieldError> for ServerStop {
    fn from(error: HubFieldError) -> Self {
        Self::Config(error.to_string())
    }
}

/// One line per wrong field.
#[must_use]
pub fn config_errors(errors: &[HubFieldError]) -> ServerStop {
    let lines: Vec<String> = errors.iter().map(ToString::to_string).collect();
    ServerStop::Config(lines.join("\n"))
}

/// Parses a `regia-relay.toml`: the `hub.toml` schema with the relay always on. Tables for the
/// hub are checked and then ignored, so a `hub.toml` works as it is.
///
/// # Errors
///
/// [`ServerStop::Config`] names every wrong field.
pub fn parse_relay_config(text: &str) -> Result<HubDocument, ServerStop> {
    let mut doc = HubDocument::from_toml(text).map_err(|errors| config_errors(&errors))?;
    doc.relay.enabled = true;
    Ok(doc)
}

/// Loads the relay's config. A `path` the operator named has to exist. Without one,
/// [`RELAY_CONFIG_FILE`] in the working directory is read when it is there.
///
/// # Errors
///
/// [`ServerStop::Config`]: the file cannot be read or has a wrong field.
pub fn load_relay_config(path: Option<&Path>) -> Result<HubDocument, ServerStop> {
    let path = match path {
        Some(path) => path,
        None => {
            let default = Path::new(RELAY_CONFIG_FILE);
            if !default.exists() {
                eprintln!("{RELAY_CONFIG_FILE} is missing; using the built-in defaults");
                return parse_relay_config(SAMPLE_RELAY_TOML);
            }
            default
        }
    };
    let text = std::fs::read_to_string(path).map_err(|e| {
        ServerStop::Config(format!(
            "--config: expected a readable file at {} ({e})",
            path.display()
        ))
    })?;
    parse_relay_config(&text)
}

/// The address a standalone relay listens on: `--bind` (`IP` or `IP:PORT`) over the file.
///
/// # Errors
///
/// [`ServerStop::Config`]: `bind` is neither form, or the file's address is wrong.
pub fn relay_listen_addr(doc: &mut HubDocument, bind: Option<&str>) -> Result<SocketAddr, ServerStop> {
    if let Some(text) = bind {
        if let Ok(addr) = text.parse::<SocketAddr>() {
            return Ok(addr);
        }
        let ip: IpAddr = text.parse().map_err(|_| {
            ServerStop::Config(format!(
                "--bind: expected an address such as 0.0.0.0 or 0.0.0.0:7813, got `{text}`"
            ))
        })?;
        doc.relay.bind = ip.to_string();
    }
    doc.relay_addr()?
        .ok_or_else(|| ServerStop::Config("relay.enabled: expected true for a standalone relay".into()))
}

/// Opens a relay on `addr` with the pool size and the per-address rate of `section`.
///
/// `seed_port` only starts the join-code counter. The codes themselves come from the relay secret.
///
/// # Errors
///
/// [`ServerStop::Bind`]: the control port cannot be bound.
pub fn open_relay(
    addr: SocketAddr,
    section: &HubRelayFile,
    seed_port: u16,
) -> Result<RelayServer<UdpTransport>, ServerStop> {
    let config = RelayConfig {
        allocation_ports: section.allocation_cap,
        ..RelayConfig::default()
    };
    let mut relay = RelayServer::bind(addr, config, u64::from(seed_port))
        .map_err(|e| ServerStop::Bind(format!("relay.bind: expected a free UDP port ({e})")))?;
    relay.set_source_rate(section.per_address_per_sec);
    Ok(relay)
}

/// A process [`serve`] can run: the hub with its optional relay, or a relay alone.
pub trait Served {
    /// All the work of one tick, relay included.
    fn update(&mut self, now_ms: u64);
    /// Only the relay, for a datagram that arrived between two ticks.
    fn update_relay(&mut self, now_ms: u64);
    /// Applies one shutdown request. True when it was the second one, which ends the drain.
    fn note_shutdown(&mut self) -> bool;
    /// True when a started drain has nothing left to wait for.
    fn finished_draining(&self) -> bool;
    /// Waits for a relay datagram, at most `timeout_ms`.
    fn wait(&mut self, timeout_ms: u32);
}

impl<S: DatagramSocket> Served for HubProcess<S> {
    fn update(&mut self, now_ms: u64) {
        Self::update(self, now_ms);
    }

    fn update_relay(&mut self, now_ms: u64) {
        Self::update_relay(self, now_ms);
    }

    fn note_shutdown(&mut self) -> bool {
        Self::note_shutdown(self)
    }

    fn finished_draining(&self) -> bool {
        Self::finished_draining(self)
    }

    fn wait(&mut self, timeout_ms: u32) {
        Self::wait(self, timeout_ms);
    }
}

/// A relay without a hub, with the drain the hub gives its own relay: new allocations stop, and
/// the open ones keep forwarding until they end or [`HUB_RELAY_DRAIN_MS`] have passed.
pub struct RelayProcess<S: DatagramSocket> {
    relay: RelayServer<S>,
    draining: bool,
    /// `now_ms` of the first update after the drain started.
    drain_at_ms: Option<u64>,
    last_now_ms: u64,
}

impl<S: DatagramSocket> RelayProcess<S> {
    /// Runs `relay` alone.
    #[must_use]
    pub fn new(relay: RelayServer<S>) -> Self {
        Self {
            relay,
            draining: false,
            drain_at_ms: None,
            last_now_ms: 0,
        }
    }

    /// The relay's counters.
    #[must_use]
    pub fn status(&self) -> RelayStatus {
        self.relay.status()
    }

    /// True once a shutdown was requested.
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.draining
    }
}

impl<S: DatagramSocket> Served for RelayProcess<S> {
    fn update(&mut self, now_ms: u64) {
        if self.draining && self.drain_at_ms.is_none() {
            self.drain_at_ms = Some(now_ms);
        }
        self.update_relay(now_ms);
    }

    fn update_relay(&mut self, now_ms: u64) {
        self.last_now_ms = self.last_now_ms.max(now_ms);
        self.relay.update(now_ms);
    }

    fn note_shutdown(&mut self) -> bool {
        if self.draining {
            return true;
        }
        self.draining = true;
        self.relay.stop_new_allocations();
        false
    }

    fn finished_draining(&self) -> bool {
        let window_passed = self
            .drain_at_ms
            .is_some_and(|start| self.last_now_ms.saturating_sub(start) >= HUB_RELAY_DRAIN_MS);
        self.draining && (self.relay.core().allocation_count() == 0 || window_passed)
    }

    fn wait(&mut self, timeout_ms: u32) {
        self.relay.wait(timeout_ms);
    }
}

/// What [`serve`] tells its caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServeEvent {
    /// [`Served::update`] ran at this many milliseconds since the start.
    Tick(u64),
    /// The first shutdown request arrived and the drain started.
    Draining,
    /// The loop ended.
    Stopped,
}

/// Runs `process` until a shutdown request has drained it, or until a second request.
///
/// The process ticks every 2 ms, however often relay traffic wakes the loop. A relay
/// datagram wakes it at once and is forwarded without the rest of the tick.
pub fn serve<P: Served>(process: &mut P, signals: &HostSignals, mut on_event: impl FnMut(&P, ServeEvent)) {
    let start = Instant::now();
    let mut next_tick_ms = 0u64;
    loop {
        if signals.take_shutdown() {
            if process.note_shutdown() {
                break;
            }
            signals.mark_draining();
            on_event(process, ServeEvent::Draining);
            next_tick_ms = 0;
        }
        let now_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        if now_ms >= next_tick_ms {
            process.update(now_ms);
            on_event(process, ServeEvent::Tick(now_ms));
            next_tick_ms = now_ms.saturating_add(u64::from(TICK_MS));
        } else {
            process.update_relay(now_ms);
        }
        if process.finished_draining() {
            break;
        }
        // Neither binary reloads its file. Taking the request keeps SIGHUP from ending the process.
        let _ = signals.take_reload();
        process.wait(TICK_MS);
    }
    on_event(process, ServeEvent::Stopped);
    signals.mark_stopped();
}

/// One status line of `regia-relay`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RelayStatusLine {
    /// `listening`, `serving`, `draining` or `stopped`.
    pub state: &'static str,
    /// The bound control address.
    pub listen: String,
    /// Whole seconds since the relay started to serve.
    pub uptime_s: u64,
    /// The relay's counters, with the keys of [`RelayStatus`].
    pub relay: RelayStatus,
}

impl RelayStatusLine {
    /// The line as one JSON object.
    #[must_use]
    pub fn json(&self) -> String {
        // Strings, integers and one flat struct always serialize.
        serde_json::to_string(self).unwrap_or_default()
    }
}

impl std::fmt::Display for RelayStatusLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let r = &self.relay;
        let dropped = r
            .forward_dropped
            .saturating_add(r.host_rate_dropped)
            .saturating_add(r.relay_rate_dropped)
            .saturating_add(r.permission_dropped)
            .saturating_add(r.send_dropped);
        write!(
            f,
            "regia-relay {} on {}: up {} s, {} lobbies, {} allocations, {} of {} ports free, {} forwarded, {dropped} dropped, {} rate limited",
            self.state,
            self.listen,
            self.uptime_s,
            r.lobbies,
            r.allocations,
            r.ports_free,
            r.ports,
            r.forwarded,
            r.rate_limited,
        )
    }
}

#[cfg(test)]
mod tests {
    use regia_net::lobby::hub::DEFAULT_HUB_TOML;

    use super::*;

    /// One schema: every `relay` key reads the same in both files, for every version of the
    /// format, except that a standalone relay is always enabled.
    #[test]
    fn relay_config_matches_the_hub_relay_section() {
        let sections = [
            "",
            "[relay]\n",
            "[relay]\nenabled = false\n",
            "[relay]\nenabled = true\n",
            "[relay]\nbind = \"127.0.0.1\"\n",
            "[relay]\nport = 9001\n",
            "[relay]\nallocation_cap = 4\n",
            "[relay]\nper_address_per_sec = 0\n",
            "[relay]\nenabled = true\nbind = \"::1\"\nport = 9002\nallocation_cap = 4096\nper_address_per_sec = 5\n",
        ];
        for version in 1..=regia_net::lobby::hub::HUB_TOML_FORMAT_VERSION {
            for section in sections {
                let text = format!("format_version = {version}\n{section}");
                let mut hub =
                    HubDocument::from_toml(&text).unwrap_or_else(|e| panic!("the hub reads {text:?}: {e:?}"));
                let relay =
                    parse_relay_config(&text).unwrap_or_else(|e| panic!("the relay reads {text:?}: {e:?}"));
                assert!(relay.relay.enabled, "enabled is implied: {text:?}");
                hub.relay.enabled = true;
                assert_eq!(relay.relay, hub.relay, "{text:?}");
            }
        }
        for wrong in [
            "[relay]\nport = 0\n",
            "[relay]\nport = \"7812\"\n",
            "[relay]\nbind = \"localhost\"\n",
            "[relay]\nallocation_cap = 4097\n",
            "[relay]\nper_address_per_sec = -1\n",
            "[relay]\nprot = 7812\n",
        ] {
            let text = format!("format_version = 4\n{wrong}");
            let hub = HubDocument::from_toml(&text).expect_err("the hub refuses it");
            assert_eq!(parse_relay_config(&text), Err(config_errors(&hub)), "{text:?}");
        }
    }

    #[test]
    fn the_sample_config_parses_and_leaves_the_hubs_relay_port_free() {
        let sample = parse_relay_config(SAMPLE_RELAY_TOML).expect("the sample is valid");
        let hub = parse_relay_config(DEFAULT_HUB_TOML).expect("the hub default is valid");
        assert_ne!(sample.relay.port, hub.relay.port);
        assert_ne!(sample.relay.port, hub.file.port);
        assert_eq!(sample.relay.allocation_cap, hub.relay.allocation_cap);
        assert_eq!(sample.relay.per_address_per_sec, hub.relay.per_address_per_sec);
    }

    #[test]
    fn the_bind_flag_overrides_the_file() {
        let listen = |bind: Option<&str>| {
            let mut doc =
                parse_relay_config("format_version = 4\n[relay]\nport = 9001\n").expect("valid config");
            relay_listen_addr(&mut doc, bind).map(|a| a.to_string())
        };
        assert_eq!(listen(None).as_deref(), Ok("0.0.0.0:9001"));
        assert_eq!(listen(Some("127.0.0.1")).as_deref(), Ok("127.0.0.1:9001"));
        assert_eq!(listen(Some("127.0.0.1:0")).as_deref(), Ok("127.0.0.1:0"));
        assert_eq!(listen(Some("::1")).as_deref(), Ok("[::1]:9001"));
        assert_eq!(listen(Some("[::1]:9002")).as_deref(), Ok("[::1]:9002"));
        let Err(ServerStop::Config(message)) = listen(Some("localhost")) else {
            panic!("a name is not an address");
        };
        assert!(message.starts_with("--bind: expected"), "{message}");
    }

    #[test]
    fn a_status_line_is_one_line_in_both_forms() {
        let line = RelayStatusLine {
            state: "serving",
            listen: "127.0.0.1:7812".into(),
            uptime_s: 60,
            relay: RelayStatus::default(),
        };
        assert!(!line.to_string().contains('\n'));
        let json: serde_json::Value = serde_json::from_str(&line.json()).expect("valid JSON");
        assert_eq!(json["state"], "serving");
        assert_eq!(json["uptime_s"], 60);
        assert_eq!(json["relay"]["rate_limited"], 0);
    }
}
