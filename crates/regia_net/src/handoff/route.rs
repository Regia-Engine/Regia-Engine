// SPDX-License-Identifier: MPL-2.0
//! Successor reachability through the existing relay registration and ICE join machinery.

use std::io;
use std::net::SocketAddr;

use crate::crypto::ServerKey;
use crate::handshake::{decode_addr, encode_addr};
use crate::join_code::normalize_join_code;
use crate::server_host::{JoinError, JoinPath, JoinRoute, JoinSocket, RelayRegistrar};
use crate::socket::DatagramSocket;
use crate::wire::{WireError, WireReader, WireWriter};

use super::{HandoffError, ResumeTarget};

/// Current handoff route subformat; version 1 had only the observed address and port.
pub const HANDOFF_ROUTE_FORMAT_VERSION: u32 = 2;
/// Versions migrated by the handoff reader: an absent route tail becomes `Direct(addr)`.
pub fn handoff_route_migration_sources() -> Vec<u32> {
    vec![1]
}

/// Fingerprint of the handoff announcement and roster route tail (ADR-16153).
pub fn handoff_route_schema_fingerprint() -> String {
    "handoff-route-v2:legacy-announce(key32,port16);legacy-roster(epoch32,version32,lost32,takeover32,count8,[peer32,addr,key32,ticket16]);optional-tail(R,2,[route]);roster-tail-count8;route=direct(0,addr)|relay(1,addr,hint8,addr?,code6)".to_owned()
}

/// How a promoted successor can be reached. The roster key remains the authentication authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuccessorRoute {
    /// A LAN address or verified externally reachable UDP socket.
    Direct(SocketAddr),
    /// A reserved relay registration on the successor's future game socket.
    Relay {
        /// Rendezvous control address.
        relay: SocketAddr,
        /// Optional verified public address; advisory, never an authentication credential.
        direct_hint: Option<SocketAddr>,
        /// Code already assigned by the relay, renewed while warm and after promotion.
        join_code: [u8; 6],
    },
}

impl SuccessorRoute {
    /// A route from a live registrar, provided its ticket pins the announced promotion key.
    /// Keep updating the registrar on the same reserved game socket after announcing this route.
    pub fn from_registrar(registrar: &RelayRegistrar, key: ServerKey) -> Result<Self, HandoffError> {
        if registrar.server_key() != Some(key) {
            return Err(HandoffError::RouteIdentity);
        }
        let code = registrar.join_code().ok_or(HandoffError::RoutePending)?;
        let mut join_code = [0; 6];
        if code.len() != join_code.len() {
            return Err(HandoffError::BadRoute);
        }
        join_code.copy_from_slice(code.as_bytes());
        let route = Self::Relay {
            relay: registrar.relay(),
            direct_hint: None,
            join_code,
        };
        route.validate()?;
        Ok(route)
    }

    /// `direct` or `relay`, for the `net.migration` readout.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Direct(_) => "direct",
            Self::Relay { .. } => "relay",
        }
    }

    pub(super) fn address(self) -> SocketAddr {
        match self {
            Self::Direct(addr) => addr,
            Self::Relay { relay, .. } => relay,
        }
    }

    pub(super) fn validate(self) -> Result<(), HandoffError> {
        let valid_addr = |a: SocketAddr| a.port() != 0 && !a.ip().is_unspecified() && !a.ip().is_multicast();
        match self {
            Self::Direct(addr) if valid_addr(addr) => Ok(()),
            Self::Relay {
                relay,
                direct_hint,
                join_code,
            } if valid_addr(relay)
                && direct_hint.is_none_or(valid_addr)
                && std::str::from_utf8(&join_code)
                    .ok()
                    .is_some_and(|s| normalize_join_code(s).as_deref() == Some(s)) =>
            {
                Ok(())
            }
            _ => Err(HandoffError::BadRoute),
        }
    }

    pub(super) fn encode(self, w: &mut WireWriter) {
        match self {
            Self::Direct(addr) => {
                w.u8(0);
                encode_addr(w, addr);
            }
            Self::Relay {
                relay,
                direct_hint,
                join_code,
            } => {
                w.u8(1);
                encode_addr(w, relay);
                w.u8(u8::from(direct_hint.is_some()));
                if let Some(addr) = direct_hint {
                    encode_addr(w, addr);
                }
                w.raw(&join_code);
            }
        }
    }

    pub(super) fn decode(r: &mut WireReader<'_>) -> Result<Self, HandoffError> {
        let route = match r.u8()? {
            0 => Self::Direct(decode_addr(r)?),
            1 => Self::Relay {
                relay: decode_addr(r)?,
                direct_hint: match r.u8()? {
                    0 => None,
                    1 => Some(decode_addr(r)?),
                    _ => return Err(HandoffError::BadRoute),
                },
                join_code: r.array()?,
            },
            _ => return Err(HandoffError::BadRoute),
        };
        route.validate()?;
        Ok(route)
    }
}

pub(super) fn write_tail(w: &mut WireWriter) {
    w.u8(b'R');
    w.u8(HANDOFF_ROUTE_FORMAT_VERSION as u8);
}

pub(super) fn read_tail(r: &mut WireReader<'_>) -> Result<(), HandoffError> {
    if r.u8()? != b'R' || u32::from(r.u8()?) != HANDOFF_ROUTE_FORMAT_VERSION {
        return Err(HandoffError::Malformed(WireError::Invalid(
            "handoff route version",
        )));
    }
    Ok(())
}

/// Failure to resolve the route of a handoff resume attempt.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResumeRouteError {
    /// The relay did not resolve or allocate a path.
    #[error("handoff route lookup: {0}")]
    Join(#[from] JoinError),
    /// A resolved code points at a different server identity.
    #[error("handoff route identity differs from the roster")]
    Identity,
}

impl ResumeRouteError {
    /// Stable lowercase agent/log code. The lookup retains its existing `JoinError` code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Join(e) => e.code(),
            Self::Identity => "handoff_route_identity",
        }
    }
}

/// The game half of a resolved handoff route.
pub enum ResumeSocket<S> {
    /// An unchanged direct transport.
    Direct(S),
    /// A socket whose path is driven by [`ResumePath::update`].
    Relay(JoinSocket<S>),
}

impl<S: DatagramSocket> DatagramSocket for ResumeSocket<S> {
    fn send_to(&mut self, bytes: &[u8], to: SocketAddr) -> io::Result<()> {
        match self {
            Self::Direct(s) => s.send_to(bytes, to),
            Self::Relay(s) => s.send_to(bytes, to),
        }
    }
    fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        match self {
            Self::Direct(s) => s.recv_from(buf),
            Self::Relay(s) => s.recv_from(buf),
        }
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        match self {
            Self::Direct(s) => s.local_addr(),
            Self::Relay(s) => s.local_addr(),
        }
    }
    fn batches_receive(&self) -> bool {
        match self {
            Self::Direct(s) => s.batches_receive(),
            Self::Relay(s) => s.batches_receive(),
        }
    }
    fn recv_batch(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        out: &mut [(usize, SocketAddr)],
    ) -> io::Result<usize> {
        match self {
            Self::Direct(s) => s.recv_batch(buf, stride, out),
            Self::Relay(s) => s.recv_batch(buf, stride, out),
        }
    }
    fn max_datagram_size(&self, dest: SocketAddr) -> usize {
        match self {
            Self::Direct(s) => s.max_datagram_size(dest),
            Self::Relay(s) => s.max_datagram_size(dest),
        }
    }
    fn raise_send_buffer(&mut self, bytes: usize) -> Option<crate::socket::SocketReport> {
        match self {
            Self::Direct(s) => s.raise_send_buffer(bytes),
            Self::Relay(s) => s.raise_send_buffer(bytes),
        }
    }

    fn socket_report(&self) -> Option<crate::socket::SocketReport> {
        match self {
            Self::Direct(s) => s.socket_report(),
            Self::Relay(s) => s.socket_report(),
        }
    }
}

/// Resolves and drives a resume transport without ECS. Retain it for the connection's lifetime:
/// call [`Self::update`] before receiving each frame, including after the socket was taken.
pub struct ResumePath<S> {
    direct: Option<S>,
    path: Option<JoinPath<S>>,
    key: ServerKey,
    addr: SocketAddr,
    rejected: bool,
}

impl<S: DatagramSocket> ResumePath<S> {
    /// Starts resolving `target`. The allocation key is random and private to this client.
    pub fn new(
        socket: S,
        target: &ResumeTarget,
        allocation_key: [u8; crate::relay::RELAY_ALLOCATION_KEY_BYTES],
    ) -> Result<Self, ResumeRouteError> {
        let (direct, path) = match target.route {
            SuccessorRoute::Direct(_) => (Some(socket), None),
            SuccessorRoute::Relay { relay, join_code, .. } => {
                let code = std::str::from_utf8(&join_code).map_err(|_| JoinError::BadCode(String::new()))?;
                (None, Some(JoinPath::new(socket, relay, code, allocation_key)?))
            }
        };
        Ok(Self {
            direct,
            path,
            key: target.server_key,
            addr: target.addr,
            rejected: false,
        })
    }

    /// Advances ICE/relay fallback and refresh. A mismatched lookup is rejected permanently;
    /// the roster key must still be pinned with [`ResumeTarget::client_config`] in the endpoint.
    pub fn update(&mut self, now_ms: u64) -> Result<(), ResumeRouteError> {
        let _span = tracing::trace_span!("net.handoff_route_update").entered();
        if self.rejected {
            return Err(ResumeRouteError::Identity);
        }
        if let Some(path) = &mut self.path {
            path.update(now_ms);
            if let Some(error) = path.error() {
                return Err(error.clone().into());
            }
            if let Some(ticket) = path.ticket() {
                if ticket.server_key != Some(self.key) {
                    self.rejected = true;
                    return Err(ResumeRouteError::Identity);
                }
                self.addr = ticket.addr;
            }
        }
        Ok(())
    }

    /// Takes the socket and resolved endpoint address once; `None` while lookup is pending.
    pub fn take_socket(&mut self) -> Option<(ResumeSocket<S>, SocketAddr)> {
        if self.rejected {
            return None;
        }
        if let Some(socket) = self.direct.take() {
            return Some((ResumeSocket::Direct(socket), self.addr));
        }
        let path = self.path.as_mut()?;
        if path.ticket()?.server_key != Some(self.key) || path.error().is_some() {
            return None;
        }
        Some((ResumeSocket::Relay(path.take_socket()?), self.addr))
    }

    /// Current selected path, when this is a relay-capable route.
    pub fn route(&self) -> Option<JoinRoute> {
        self.path.as_ref().map(JoinPath::route)
    }

    /// ICE checks of the relay-capable route, for diagnostics.
    pub fn checks(&self) -> Option<&crate::nat::CheckAgent> {
        self.path.as_ref().and_then(JoinPath::checks)
    }
}

/// Reads a legacy or current announcement/roster and writes its canonical current representation.
/// Legacy addresses migrate to `Direct` and retain their bytes. Grants do not contain routes.
/// This migrates captured payloads; live peers use the same reader automatically.
pub fn migrate_handoff_route_payload(bytes: &[u8]) -> Result<Vec<u8>, HandoffError> {
    let mut r = WireReader::new(bytes);
    match r.u8()? {
        super::KIND_ANNOUNCE => Ok(super::Announce::decode(&mut r)?.encode()),
        super::KIND_ROSTER => Ok(super::Roster::decode(&mut r)?.encode()),
        kind => Err(HandoffError::WrongKind(kind)),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Announce, HandoffClient, HandoffConfig, KIND_ROSTER, Roster};
    use super::*;
    use crate::session::PeerId;

    const V1_ANNOUNCE: &[u8] =
        include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/handoff-route/v1.bin");
    const V2_ANNOUNCE: &[u8] =
        include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/handoff-route/v2.bin");
    const V1_ROSTER: &[u8] =
        include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/handoff-route/v1-roster.bin");
    const V2_ROSTER: &[u8] =
        include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/handoff-route/v2-roster.bin");

    #[test]
    fn corpus_migrates_legacy_direct_and_roundtrips_relay_exactly() {
        for bytes in [V1_ANNOUNCE, V2_ANNOUNCE, V1_ROSTER, V2_ROSTER] {
            assert_eq!(migrate_handoff_route_payload(bytes).expect("migrate"), bytes);
            for cut in 0..bytes.len() {
                // A complete legacy prefix is a valid legacy message, not a truncated extension.
                if (bytes[0] == super::super::KIND_ANNOUNCE && cut == V1_ANNOUNCE.len())
                    || (bytes[0] == KIND_ROSTER && cut == V1_ROSTER.len())
                {
                    continue;
                }
                assert!(migrate_handoff_route_payload(&bytes[..cut]).is_err(), "cut {cut}");
            }
        }
        let mut r = WireReader::new(&V1_ROSTER[1..]);
        let roster = Roster::decode(&mut r).expect("legacy direct roster");
        assert!(matches!(roster.successors[0].route, SuccessorRoute::Direct(_)));
        let mut r = WireReader::new(&V2_ROSTER[1..]);
        let roster = Roster::decode(&mut r).expect("relay roster");
        assert!(matches!(roster.successors[0].route, SuccessorRoute::Relay { .. }));
    }

    /// Hand-off messages come from the network: any bytes give a message or an error, and what is
    /// accepted is written in the one canonical form.
    #[test]
    fn mutated_route_payloads_never_panic() {
        for bytes in [V1_ANNOUNCE, V2_ANNOUNCE, V1_ROSTER, V2_ROSTER] {
            let mut state = 0x9e37_79b9_7f4a_7c15_u64;
            for _ in 0..4000 {
                let mut copy = bytes.to_vec();
                for _ in 0..=state % 3 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    let at = (state % copy.len() as u64) as usize;
                    copy[at] = (state >> 32) as u8;
                }
                if state.is_multiple_of(5) {
                    copy.truncate((state >> 40) as usize % (copy.len() + 1));
                }
                if let Ok(canonical) = migrate_handoff_route_payload(&copy) {
                    assert_eq!(
                        migrate_handoff_route_payload(&canonical).as_ref(),
                        Ok(&canonical),
                        "{copy:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn stale_and_same_version_forged_routes_do_not_replace_the_roster() {
        let mut client = HandoffClient::new(HandoffConfig::default());
        client.set_peer(PeerId(3));
        client.on_payload(V2_ROSTER).expect("roster");
        let original = client.roster().expect("held").clone();
        let mut forged = original.clone();
        forged.successors[0].route = SuccessorRoute::Relay {
            relay: forged.successors[0].addr,
            direct_hint: None,
            join_code: *b"ABC235",
        };
        assert_eq!(client.on_payload(&forged.encode()), Err(HandoffError::Stale));
        forged.version = 0;
        assert_eq!(client.on_payload(&forged.encode()), Err(HandoffError::Stale));
        assert_eq!(
            client.on_payload(&V2_ROSTER[..V1_ROSTER.len()]),
            Err(HandoffError::Stale)
        );
        assert_eq!(client.roster(), Some(&original));
        assert_eq!(client.status().last_refusal.as_deref(), Some("handoff_stale"));
    }

    #[test]
    fn invalid_route_versions_addresses_codes_and_trailing_bytes_are_refused() {
        let mut zero_port = V2_ANNOUNCE.to_vec();
        zero_port[43..45].fill(0);
        let mut bad_code = V2_ANNOUNCE.to_vec();
        *bad_code.last_mut().expect("code byte") = b'!';
        let mut bad_version = V2_ANNOUNCE.to_vec();
        bad_version[36] = 99;
        let mut trailing = V2_ANNOUNCE.to_vec();
        trailing.push(0);
        for bytes in [zero_port, bad_code, bad_version, trailing] {
            assert!(migrate_handoff_route_payload(&bytes).is_err());
        }
        let route = SuccessorRoute::Relay {
            relay: "192.0.2.1:7800".parse().expect("relay"),
            direct_hint: None,
            join_code: *b"ABC234",
        };
        let mut r = WireReader::new(&V2_ANNOUNCE[1..]);
        assert_eq!(Announce::decode(&mut r).expect("announce").route, Some(route));
    }

    #[test]
    fn a_successor_waits_for_its_current_reserved_route_in_the_roster() {
        use super::super::HandoffHost;
        use crate::crypto::ServerIdentity;
        let mut host = HandoffHost::with_secret(HandoffConfig::default(), [45; 32]);
        host.set_peers(&[(PeerId(1), "192.0.2.1:41001".parse().expect("old path"))]);
        host.set_successors(&[PeerId(1)]);
        let mut client = HandoffClient::new(HandoffConfig::default())
            .with_identity(ServerIdentity::derived(&[46; 32]).expect("identity"))
            .with_port(7780);
        client.set_peer(PeerId(1));
        let route = |join_code| SuccessorRoute::Relay {
            relay: "192.0.2.1:7800".parse().expect("relay"),
            direct_hint: None,
            join_code,
        };
        client.set_route(route(*b"ABC234")).expect("route");
        client.set_appointed(true);
        host.on_payload(PeerId(1), &client.poll_out().expect("announce"))
            .expect("announce");
        for out in host.poll() {
            client.on_payload(&out.bytes).expect("grant/roster");
        }
        assert!(client.plan(0).is_some());
        client.set_route(route(*b"ABC235")).expect("new route");
        assert!(
            client.plan(0).is_none(),
            "the held roster still names the old reservation"
        );
        host.on_payload(PeerId(1), &client.poll_out().expect("reannounce"))
            .expect("announce");
        for out in host.poll() {
            client.on_payload(&out.bytes).expect("grant/roster");
        }
        assert_eq!(client.plan(0).expect("matching route").route, route(*b"ABC235"));
    }
}
