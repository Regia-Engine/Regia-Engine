// SPDX-License-Identifier: MPL-2.0
//! A host's relay side (spec 120 § 10.7, ADR-8183), without the ECS (ADR-16167): the local relay
//! of `--relay local`, the registrar that publishes the host's join code from its game socket, the
//! port mapping and host check of the hosting flow, and the once-a-second relay report.
//!
//! [`HostRelay`] is driven by an explicit [`HostRelay::pump`] each tick. The ECS `ServerHost`
//! runs its `--relay` flow through it; a game without the `ecs` feature runs the same flow beside
//! a `session::driver::SessionHostDriver` hosted on the game half of
//! [`relay_split`](super::relay_path::relay_split).

use std::net::SocketAddr;

use super::join::{JoinError, JoinTicket, LocalRelay, RelayRegistrar, RelaySpec};
use super::relay_path::RelayControlPort;
use crate::crypto::ServerKey;
use crate::socket::DatagramSocket;

/// Why [`HostRelay::prepare`] or [`HostRelay::start`] failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostRelayError {
    /// The relay text is not `local[:port]` or an address (a configuration error).
    Spec(JoinError),
    /// A socket could not open: the local relay's port or the registrar's socket.
    Bind(JoinError),
}

impl HostRelayError {
    /// The join error underneath.
    pub fn join_error(&self) -> &JoinError {
        match self {
            Self::Spec(e) | Self::Bind(e) => e,
        }
    }
}

impl std::fmt::Display for HostRelayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self.join_error(), f)
    }
}

impl std::error::Error for HostRelayError {}

/// How a host registers with its relay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostRelayOptions {
    /// Publish only the relay route, never the host's own address (`--relay-only`, ADR-10399):
    /// every client plays through the relay, and the hosting flow (mapping, host check) is
    /// skipped.
    pub relay_only: bool,
    /// Never map the game port at the gateway (`--no-port-map`, N-19, ADR-10069): the host check
    /// reports `port_map_disabled`.
    pub no_port_map: bool,
}

/// Whether the host maps its game port for a registration with `relay`: `Ok` to map, or the code
/// the host check reports instead: `port_map_off` for a relay on this machine (no NAT between),
/// `port_map_disabled` for `--no-port-map` (N-19, ADR-10069).
pub(crate) fn port_map_choice(relay: SocketAddr, no_port_map: bool) -> Result<(), &'static str> {
    if relay.ip().is_loopback() {
        Err("port_map_off")
    } else if no_port_map {
        Err("port_map_disabled")
    } else {
        Ok(())
    }
}

/// A host's relay side: an optional local relay, the registrar, the port mapping worker, and the
/// lines the host's console prints (`relay <addr>`, `port mapped ...`, `host check ...`,
/// `join code <code> relay <addr>`).
#[derive(Default)]
pub struct HostRelay {
    registrar: Option<RelayRegistrar>,
    port_map: Option<crate::port_map::PortMapWorker>,
    host_check_logged: bool,
    local_relay: Option<LocalRelay>,
    next_report_ms: u64,
    console: Vec<String>,
}

impl std::fmt::Debug for HostRelay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostRelay")
            .field("relay", &self.relay_addr())
            .field("join_code", &self.join_code())
            .field("local_relay", &self.local_relay.is_some())
            .finish()
    }
}

impl HostRelay {
    /// No relay.
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn has_port_map(&self) -> bool {
        self.port_map.is_some()
    }

    /// Parses a relay spec (`local`, `local:<port>` or `<ip>:<port>`) and starts the local relay
    /// when it names one; the relay's address, which the game socket is split for
    /// ([`relay_split`](super::relay_path::relay_split)) before [`Self::start`].
    ///
    /// # Errors
    ///
    /// [`HostRelayError::Spec`] for a text that is not a relay spec, [`HostRelayError::Bind`]
    /// when the local relay's port does not open.
    pub fn prepare(&mut self, spec: &str) -> Result<SocketAddr, HostRelayError> {
        let spec = RelaySpec::parse(spec).map_err(HostRelayError::Spec)?;
        Ok(match spec {
            RelaySpec::Local(port) => {
                let secret = crate::handshake::fresh_secret();
                let mut seed = [0u8; 8];
                seed.copy_from_slice(&secret[..8]);
                let local = LocalRelay::bind(port, u64::from_le_bytes(seed)).map_err(HostRelayError::Bind)?;
                let at = local.addr();
                tracing::info!(relay = %at, "server host: local relay running");
                self.console.push(format!("relay {at}"));
                self.local_relay = Some(local);
                at
            }
            RelaySpec::Remote(at) => at,
        })
    }

    /// Starts the registration with `relay` for the game port at `game_port`. With the control
    /// half of the game socket it registers from the game socket (spec 120 § 10.7), so a host
    /// behind a NAT is reachable through the relay; without one (a game that binds its own port
    /// without a link protocol) a separate registrar socket publishes the port in the ticket.
    /// `server_key` is the game port's key, deposited with the code so a joiner pins it.
    ///
    /// # Errors
    ///
    /// [`HostRelayError::Bind`] when the registrar's own socket does not open.
    pub fn start<S: DatagramSocket + Send + 'static>(
        &mut self,
        relay: SocketAddr,
        game_port: SocketAddr,
        server_key: Option<ServerKey>,
        control: Option<RelayControlPort<S>>,
        options: HostRelayOptions,
        now_ms: u64,
    ) -> Result<(), HostRelayError> {
        let on_game_socket = control.is_some();
        let registrar = match control {
            Some(control) => {
                let activity = control.port_activity();
                RelayRegistrar::new(
                    Box::new(control),
                    relay,
                    &JoinTicket::from_game_socket(server_key),
                )
                .map(|r| r.with_port_activity(activity))
            }
            None => {
                tracing::warn!(
                    "server host: the game binds its own port: the relay registration uses its own socket, so a host behind a NAT is reachable only directly"
                );
                RelayRegistrar::udp(
                    relay,
                    &JoinTicket {
                        addr: game_port,
                        server_key,
                    },
                )
            }
        }
        .map_err(HostRelayError::Bind)?;
        let mut registrar = registrar;
        let hide = options.relay_only;
        if hide {
            registrar = registrar.relay_only();
        }
        if on_game_socket && !hide {
            // The hosting flow (spec 120 § 10.7): map the game port, check that a stranger reaches
            // it, and measure the uplink. A relay on this machine has no NAT between it and the
            // host: nothing to map or measure.
            let remote = !relay.ip().is_loopback();
            let mapping = port_map_choice(relay, options.no_port_map);
            registrar.start_host_check(
                crate::host_check::HostCheckConfig {
                    measure_uplink: remote,
                    ..crate::host_check::HostCheckConfig::default()
                },
                now_ms,
            );
            if let Err(code) = mapping {
                registrar.clear_port_mapping(code, now_ms);
            } else {
                let client_ip = crate::nat::host_candidate_addrs(game_port, relay)
                    .into_iter()
                    .find_map(|a| match a.ip() {
                        std::net::IpAddr::V4(ip) => Some(ip),
                        std::net::IpAddr::V6(_) => None,
                    });
                self.port_map = Some(match client_ip {
                    Some(ip) => crate::port_map::PortMapWorker::start(game_port.port(), ip),
                    None => crate::port_map::PortMapWorker::failed("port_map_unavailable"),
                });
            }
        }
        self.registrar = Some(registrar);
        Ok(())
    }

    /// Runs the local relay, the port mapping and the registrar for one tick. True when the
    /// once-a-second relay report is due: publish [`Self::report`] then (`net.relay_status`).
    pub fn pump(&mut self, now_ms: u64) -> bool {
        let _span = tracing::trace_span!("host_relay_pump").entered();
        if let Some(relay) = &mut self.local_relay {
            relay.update(now_ms);
        }
        if let (Some(worker), Some(registrar)) = (&self.port_map, &mut self.registrar) {
            for event in worker.poll() {
                match event {
                    crate::port_map::PortMapEvent::Mapped {
                        mapper,
                        mapping,
                        renewals,
                    } => {
                        if renewals == 0 {
                            tracing::info!(mapper, external = %mapping.external, "server host: port mapped");
                            self.console
                                .push(format!("port mapped {} ({mapper})", mapping.external));
                        }
                        registrar.set_port_mapping(mapper, &mapping, renewals, now_ms);
                    }
                    crate::port_map::PortMapEvent::Failed(code) => registrar.clear_port_mapping(code, now_ms),
                    crate::port_map::PortMapEvent::Lapsed => {
                        tracing::warn!("server host: the port mapping lapsed");
                        registrar.clear_port_mapping("port_map_lapsed", now_ms);
                    }
                }
            }
        }
        let learned = self.registrar.as_mut().is_some_and(|r| r.update(now_ms));
        if let Some(relay) = &mut self.local_relay {
            relay.update(now_ms);
        }
        if !self.host_check_logged
            && let Some(check) = self.registrar.as_ref().and_then(RelayRegistrar::host_check)
            && check.done
        {
            self.host_check_logged = true;
            let clients = check
                .estimated_clients
                .map_or_else(|| "unknown".to_owned(), |n| n.to_string());
            tracing::info!(
                reachable = %check.reachable,
                mapping = ?check.mapping.as_ref().map(|m| &m.external),
                uplink_bytes_per_second = ?check.uplink_bytes_per_second,
                estimated_clients = %clients,
                "server host: host check"
            );
            self.console.push(format!(
                "host check reachable {} clients {clients}",
                check.reachable
            ));
        }
        if learned && let Some(registrar) = &self.registrar {
            let code = registrar.join_code().unwrap_or_default().to_owned();
            tracing::info!(join_code = %code, relay = %registrar.relay(), "server host: join code");
            self.console
                .push(format!("join code {code} relay {}", registrar.relay()));
        }
        if (self.registrar.is_some() || self.local_relay.is_some()) && now_ms >= self.next_report_ms {
            self.next_report_ms = now_ms.saturating_add(1000);
            return true;
        }
        false
    }

    /// The host's relay view (`net.relay_status`): its registration, and the local relay's
    /// counters, caps and allocations with a local relay.
    pub fn report(&self) -> crate::relay::RelayReport {
        let mut report = self
            .registrar
            .as_ref()
            .map(RelayRegistrar::report)
            .unwrap_or_default();
        if let Some(local) = &self.local_relay {
            let relay = local.report();
            report.role = if self.registrar.is_some() {
                "host+relay"
            } else {
                "relay"
            }
            .to_owned();
            report.relay = relay.relay;
            report.status = relay.status;
            report.config = relay.config;
            report.allocations = relay.allocations;
        }
        report
    }

    /// Takes the console lines written since the last call.
    pub fn drain_console(&mut self) -> Vec<String> {
        std::mem::take(&mut self.console)
    }

    /// The join code, once the relay gave one.
    pub fn join_code(&self) -> Option<&str> {
        self.registrar.as_ref().and_then(RelayRegistrar::join_code)
    }

    /// Withdraws the join code on the relay (N-19, ADR-10069): see
    /// [`RelayRegistrar::revoke_code`]. False without a registration.
    pub fn revoke_join_code(&mut self, now_ms: u64) -> bool {
        match self.registrar.as_mut() {
            Some(registrar) => {
                registrar.revoke_code(now_ms);
                true
            }
            None => false,
        }
    }

    /// True once the relay confirmed [`Self::revoke_join_code`].
    pub fn join_code_revoked(&self) -> bool {
        self.registrar.as_ref().is_some_and(RelayRegistrar::code_revoked)
    }

    /// The local relay's state; `None` for a remote relay or none.
    pub fn relay_status(&self) -> Option<crate::relay::RelayStatus> {
        self.local_relay.as_ref().map(LocalRelay::status)
    }

    /// The relay the host registers with, the local one's address included.
    pub fn relay_addr(&self) -> Option<SocketAddr> {
        self.registrar.as_ref().map(RelayRegistrar::relay)
    }

    /// The registrar, once [`Self::start`] ran.
    pub fn registrar(&self) -> Option<&RelayRegistrar> {
        self.registrar.as_ref()
    }

    /// The registrar, to add candidate sources or read its NAT report.
    pub fn registrar_mut(&mut self) -> Option<&mut RelayRegistrar> {
        self.registrar.as_mut()
    }

    /// Deletes the port mapping at the gateway (spec 120 § 10.7); call once when the host stops.
    pub fn stop(&mut self) {
        if let Some(mut worker) = self.port_map.take() {
            worker.stop();
        }
    }
}
