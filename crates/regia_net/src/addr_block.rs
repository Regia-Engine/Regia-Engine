// SPDX-License-Identifier: MPL-2.0
//! The address block one subscriber controls (ADR-3283): one IPv4 address, or one IPv6 /64.
//!
//! An IPv6 subscriber is normally given a whole /64 or more (RFC 6177 § 2; the low 64 bits are
//! the interface identifier, RFC 4291 § 2.5.1), so it can rotate source addresses inside it at no
//! cost. Every per-address rule of `regia_net` (the per-address slot cap, IP bans, the pre-session
//! token buckets, the handshake table, the relay's per-address lobby cap) therefore counts an IPv6
//! source by its /64, through this one helper. An IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) is
//! its IPv4 address, so a dual-stack socket cannot give one host two spellings.
//!
//! A transport whose peers have no address of their own (Steam messages, the browser gateway) makes
//! one up from the peer's id under [`SYNTHETIC_PEER_PREFIX`]. Those addresses differ only in the
//! low 64 bits, so there the whole address is the block: one peer, not every peer of the transport.
//! The prefix is unique-local (RFC 4193), so no public address lies in it.

use std::fmt;
use std::net::{IpAddr, Ipv6Addr};

/// Bits of an IPv6 address that name its block (the rest is the interface identifier).
pub const IPV6_BLOCK_PREFIX: u8 = 64;

/// First three 16-bit groups of every address a transport makes up from a peer id
/// (`fd52:6567:6961::/48`; the bytes after `fd` spell "Regia"). Each such address is its own
/// block.
pub const SYNTHETIC_PEER_PREFIX: [u16; 3] = [0xfd52, 0x6567, 0x6961];

/// The block an address belongs to: its IPv4 address, its IPv6 /64 network address, or the whole
/// address of a peer under [`SYNTHETIC_PEER_PREFIX`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AddrBlock(IpAddr);

impl AddrBlock {
    /// The block of `ip`. IPv4-mapped IPv6 addresses are taken as IPv4.
    pub fn of(ip: IpAddr) -> Self {
        match ip.to_canonical() {
            IpAddr::V4(v4) => Self(IpAddr::V4(v4)),
            IpAddr::V6(v6) if is_synthetic(v6) => Self(IpAddr::V6(v6)),
            IpAddr::V6(v6) => {
                let host_bits = 128 - u32::from(IPV6_BLOCK_PREFIX);
                let network = (u128::from(v6) >> host_bits) << host_bits;
                Self(IpAddr::V6(Ipv6Addr::from(network)))
            }
        }
    }

    /// The block's prefix length: 32 for IPv4, [`IPV6_BLOCK_PREFIX`] for IPv6, and 128 for a
    /// peer under [`SYNTHETIC_PEER_PREFIX`].
    pub fn prefix_len(self) -> u8 {
        match self.0 {
            IpAddr::V4(_) => 32,
            IpAddr::V6(v6) if is_synthetic(v6) => 128,
            IpAddr::V6(_) => IPV6_BLOCK_PREFIX,
        }
    }

    /// The block's network address (the IPv4 address itself, the /64 with a zero host part, or
    /// the whole address of a peer under [`SYNTHETIC_PEER_PREFIX`]).
    pub fn network(self) -> IpAddr {
        self.0
    }

    /// True when `ip` lies in this block.
    pub fn contains(self, ip: IpAddr) -> bool {
        Self::of(ip) == self
    }

    /// Sixteen bytes that identify the block (IPv4 as its mapped form), for keyed hashing.
    pub fn key_bytes(self) -> [u8; 16] {
        match self.0 {
            IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
            IpAddr::V6(v6) => v6.octets(),
        }
    }
}

impl fmt::Display for AddrBlock {
    /// `192.0.2.9` for IPv4, `2001:db8:1:2::/64` for IPv6.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            IpAddr::V4(v4) => write!(f, "{v4}"),
            IpAddr::V6(v6) => write!(f, "{v6}/{}", self.prefix_len()),
        }
    }
}

fn is_synthetic(ip: Ipv6Addr) -> bool {
    ip.segments()[..3] == SYNTHETIC_PEER_PREFIX
}

/// True when `a` and `b` lie in one [`AddrBlock`].
pub fn same_block(a: IpAddr, b: IpAddr) -> bool {
    AddrBlock::of(a) == AddrBlock::of(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().expect("ip")
    }

    #[test]
    fn blocks_are_one_v4_address_or_one_v6_64() {
        assert!(same_block(ip("2001:db8:1:2::1"), ip("2001:db8:1:2:ffff::9")));
        assert!(!same_block(ip("2001:db8:1:2::1"), ip("2001:db8:1:3::1")));
        assert!(same_block(ip("::ffff:10.0.0.1"), ip("10.0.0.1")));
        assert!(!same_block(ip("10.0.0.1"), ip("10.0.0.2")));
        assert!(AddrBlock::of(ip("2001:db8::")).contains(ip("2001:db8::ffff:ffff:ffff:ffff")));
        assert!(!AddrBlock::of(ip("::1")).contains(ip("::2:0:0:0:1")));
    }

    /// Peers of one transport share the upper 64 bits of their made-up addresses; a block of all
    /// of them would let one peer spend every other peer's limits and earn them its bans.
    #[test]
    fn a_made_up_peer_address_is_its_own_block() {
        let (a, b) = (
            ip("fd52:6567:6961:0:110:1:0:42"),
            ip("fd52:6567:6961:0:110:1:0:43"),
        );
        assert!(!same_block(a, b));
        assert!(same_block(a, a));
        assert_ne!(AddrBlock::of(a).key_bytes(), AddrBlock::of(b).key_bytes());
        assert_eq!(AddrBlock::of(a).to_string(), "fd52:6567:6961:0:110:1:0:42/128");
        assert_eq!(AddrBlock::of(a).prefix_len(), 128);
        // Any other unique-local network keeps the /64 rule.
        assert!(same_block(ip("fd52:6567:6962::1"), ip("fd52:6567:6962::2")));
        assert_eq!(AddrBlock::of(ip("fd52:6567:6962::1")).prefix_len(), 64);
        assert_eq!(AddrBlock::of(ip("10.0.0.1")).prefix_len(), 32);
    }

    #[test]
    fn key_bytes_keep_v4_and_its_mapped_form_together() {
        assert_eq!(
            AddrBlock::of(ip("10.0.0.1")).key_bytes(),
            AddrBlock::of(ip("::ffff:10.0.0.1")).key_bytes()
        );
        assert_ne!(
            AddrBlock::of(ip("2001:db8::1")).key_bytes(),
            AddrBlock::of(ip("2001:db8:0:1::1")).key_bytes()
        );
    }
}
