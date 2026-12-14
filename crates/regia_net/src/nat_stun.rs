// SPDX-License-Identifier: MPL-2.0
//! One-shot RFC 5389 binding discovery on the caller's game socket (ADR-11296).
//!
//! Send `request` to `server` from exactly `base`, then route incoming replies to
//! `on_response`. No socket, DNS, clock, retry, or background thread is created here.
//! Discovery is unauthenticated; connectivity checks and the sealed handshake still decide
//! whether to use the returned address. Transaction bytes must come from a secure RNG.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use super::{Candidate, CandidateKind, CandidateSource};

const COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];

/// A single bounded STUN binding transaction and its server-reflexive candidate.
#[derive(Debug)]
pub struct StunCandidates {
    server: SocketAddr,
    base: SocketAddr,
    transaction: [u8; 12],
    expires_ms: u64,
    sent: bool,
    mapped: Option<SocketAddr>,
}

impl StunCandidates {
    /// Starts a transaction for `base`, expiring at `now_ms + lifetime_ms` (saturating).
    /// The caller supplies a resolved server and 96 bits of fresh secure randomness.
    pub fn new(
        server: SocketAddr,
        base: SocketAddr,
        transaction: [u8; 12],
        now_ms: u64,
        lifetime_ms: u64,
    ) -> Self {
        Self {
            server,
            base,
            transaction,
            expires_ms: now_ms.saturating_add(lifetime_ms),
            sent: false,
            mapped: None,
        }
    }

    /// The server to send the binding request to.
    pub fn server(&self) -> SocketAddr {
        self.server
    }

    /// The one request, or `None` after it was taken or expired. Send from the game socket.
    pub fn request(&mut self, now_ms: u64) -> Option<[u8; 20]> {
        if self.sent || now_ms >= self.expires_ms || self.base.port() == 0 {
            return None;
        }
        self.sent = true;
        let mut bytes = [0; 20];
        bytes[1] = 1;
        bytes[4..8].copy_from_slice(&COOKIE);
        bytes[8..].copy_from_slice(&self.transaction);
        Some(bytes)
    }

    /// Accepts only a complete success response from the configured server, for this
    /// transaction, before expiry. Invalid datagrams do not change the candidate. The mapped
    /// family may differ from the bind family on a dual-stack game socket.
    pub fn on_response(&mut self, from: SocketAddr, bytes: &[u8], now_ms: u64) -> bool {
        if !self.sent || from != self.server || now_ms >= self.expires_ms || self.mapped.is_some() {
            return false;
        }
        let Some(addr) = decode(bytes, &self.transaction) else {
            return false;
        };
        if addr.port() == 0 || addr.ip().is_unspecified() || addr.ip().is_multicast() {
            return false;
        }
        self.mapped = Some(addr);
        true
    }
}

impl CandidateSource for StunCandidates {
    fn candidates(&mut self, base: SocketAddr, now_ms: u64) -> Vec<Candidate> {
        if base != self.base || now_ms >= self.expires_ms {
            return Vec::new();
        }
        self.mapped
            .map(|addr| Candidate::new(CandidateKind::ServerReflexive, addr))
            .into_iter()
            .collect()
    }
}

fn decode(bytes: &[u8], transaction: &[u8; 12]) -> Option<SocketAddr> {
    if bytes.len() < 20 || bytes[..2] != [1, 1] || bytes[4..8] != COOKIE || bytes[8..20] != *transaction {
        return None;
    }
    let length = usize::from(u16::from_be_bytes([bytes[2], bytes[3]]));
    if !length.is_multiple_of(4) || length + 20 != bytes.len() {
        return None;
    }
    let mut at = 20;
    let mut mapped = None;
    while at < bytes.len() {
        let header = bytes.get(at..at + 4)?;
        let kind = u16::from_be_bytes([header[0], header[1]]);
        let len = usize::from(u16::from_be_bytes([header[2], header[3]]));
        at += 4;
        let value = bytes.get(at..at.checked_add(len)?)?;
        if kind == 0x0020 {
            // Duplicate address attributes are ambiguous; refuse them.
            if mapped.is_some() {
                return None;
            }
            mapped = Some(decode_xor(value, transaction)?);
        } else if kind < 0x8000 && !matches!(kind, 0x0001 | 0x0008) {
            // Unknown comprehension-required attribute (RFC 5389 § 7.3.1).
            return None;
        }
        at = at.checked_add(len.div_ceil(4) * 4)?;
        if at > bytes.len() {
            return None;
        }
    }
    mapped
}

fn decode_xor(value: &[u8], transaction: &[u8; 12]) -> Option<SocketAddr> {
    if value.len() < 4 || value[0] != 0 {
        return None;
    }
    let port = u16::from_be_bytes([value[2], value[3]]) ^ 0x2112;
    let ip = match (value[1], value.len()) {
        (1, 8) => {
            let mut octets = [0; 4];
            for (i, octet) in octets.iter_mut().enumerate() {
                *octet = value[i + 4] ^ COOKIE[i];
            }
            IpAddr::V4(Ipv4Addr::from(octets))
        }
        (2, 20) => {
            let mut mask = [0; 16];
            mask[..4].copy_from_slice(&COOKIE);
            mask[4..].copy_from_slice(transaction);
            for (octet, encoded) in mask.iter_mut().zip(&value[4..]) {
                *octet ^= encoded;
            }
            IpAddr::V6(Ipv6Addr::from(mask))
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}
