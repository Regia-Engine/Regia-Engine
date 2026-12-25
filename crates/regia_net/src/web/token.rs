// SPDX-License-Identifier: MPL-2.0
//! Logical browser peer ids and their internal address tokens.

use std::collections::BTreeMap;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};

use crate::addr_block::SYNTHETIC_PEER_PREFIX;

/// The port every [`peer_token`] carries. Tokens never leave the process: no packet is ever sent
/// to one by the operating system.
pub const WEB_PEER_TOKEN_PORT: u16 = 1;

/// The /64 prefix of peer tokens: a unique-local (RFC 4193, `fd00::/8`) prefix spelling "Regia"
/// (`fd52:6567:6961:5765::/64`). Not loopback, not link-local, not unspecified, so
/// [`crate::CryptoMode::Auto`] requires encryption for every token.
const PEER_PREFIX: [u16; 4] = [
    SYNTHETIC_PEER_PREFIX[0],
    SYNTHETIC_PEER_PREFIX[1],
    SYNTHETIC_PEER_PREFIX[2],
    0x5765,
];

/// The address a browser `NetClient` dials: the server behind the gateway, as one token in a
/// separate /64 of the same unique-local prefix. The real server address is never in a package.
pub const WEB_SERVER_TOKEN: SocketAddr = SocketAddr::V6(SocketAddrV6::new(
    Ipv6Addr::new(0xfd52, 0x6567, 0x6961, 0x5373, 0, 0, 0, 1),
    WEB_PEER_TOKEN_PORT,
    0,
    0,
));

/// A logical browser peer: the identity the gateway and session see, instead of a fictitious UDP
/// address. Ids are allocated once and never reused, so a reconnect is a new peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WebPeerId(pub u64);

/// The internal [`SocketAddr`] token for `id`, for APIs that key peers by address.
pub fn peer_token(id: WebPeerId) -> SocketAddr {
    let v = id.0;
    let ip = Ipv6Addr::new(
        PEER_PREFIX[0],
        PEER_PREFIX[1],
        PEER_PREFIX[2],
        PEER_PREFIX[3],
        (v >> 48) as u16,
        (v >> 32) as u16,
        (v >> 16) as u16,
        v as u16,
    );
    SocketAddr::V6(SocketAddrV6::new(ip, WEB_PEER_TOKEN_PORT, 0, 0))
}

/// The peer id of a token made by [`peer_token`]; `None` for any other address.
pub fn token_peer(addr: SocketAddr) -> Option<WebPeerId> {
    let SocketAddr::V6(v6) = addr else {
        return None;
    };
    if v6.port() != WEB_PEER_TOKEN_PORT || v6.flowinfo() != 0 || v6.scope_id() != 0 {
        return None;
    }
    let s = v6.ip().segments();
    if s[..4] != PEER_PREFIX {
        return None;
    }
    Some(WebPeerId(
        (u64::from(s[4]) << 48) | (u64::from(s[5]) << 32) | (u64::from(s[6]) << 16) | u64::from(s[7]),
    ))
}

/// Allocates peer ids and binds each to the authenticated identity it was admitted with (a hash of
/// the join grant or player key). Ids start at 1 and are never reused.
#[derive(Debug, Default)]
pub struct WebPeerTokens {
    next: u64,
    bound: BTreeMap<WebPeerId, [u8; 32]>,
}

impl WebPeerTokens {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// A fresh peer id and token bound to `identity`.
    pub fn allocate(&mut self, identity: [u8; 32]) -> (WebPeerId, SocketAddr) {
        self.next = self.next.saturating_add(1);
        let id = WebPeerId(self.next);
        self.bound.insert(id, identity);
        (id, peer_token(id))
    }

    /// The identity bound to the peer behind `addr`, when it is a live token.
    pub fn identity(&self, addr: SocketAddr) -> Option<&[u8; 32]> {
        self.bound.get(&token_peer(addr)?)
    }

    /// Releases `id`. Its token is never handed out again.
    pub fn release(&mut self, id: WebPeerId) -> bool {
        self.bound.remove(&id).is_some()
    }

    /// Live peers.
    pub fn len(&self) -> usize {
        self.bound.len()
    }

    /// True when no peer is live.
    pub fn is_empty(&self) -> bool {
        self.bound.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CryptoMode;
    use crate::crypto::is_loopback;

    #[test]
    fn tokens_round_trip_and_are_never_loopback() {
        for v in [0, 1, 2, 0xFFFF, 1 << 40, u64::MAX] {
            let addr = peer_token(WebPeerId(v));
            assert_eq!(token_peer(addr), Some(WebPeerId(v)));
            assert!(!is_loopback(addr));
            assert!(CryptoMode::Auto.requires(addr));
        }
        assert!(!is_loopback(WEB_SERVER_TOKEN));
        assert!(CryptoMode::Auto.requires(WEB_SERVER_TOKEN));
        assert_eq!(token_peer(WEB_SERVER_TOKEN), None);
        assert_eq!(token_peer(SocketAddr::from(([127, 0, 0, 1], 1))), None);
    }

    #[test]
    fn ids_are_never_reused_and_bind_identity() {
        let mut t = WebPeerTokens::new();
        let (a, ta) = t.allocate([1; 32]);
        assert!(t.release(a));
        let (b, tb) = t.allocate([2; 32]);
        assert_ne!(a, b);
        assert_ne!(ta, tb);
        assert_eq!(t.identity(ta), None);
        assert_eq!(t.identity(tb), Some(&[2; 32]));
        assert_eq!(t.len(), 1);
    }
}
