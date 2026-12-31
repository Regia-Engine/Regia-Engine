// SPDX-License-Identifier: MPL-2.0
//! Bounded server state between `KeyInit` and the join: one entry per address, a short lifetime,
//! and a limit on how much curve work a second may cost. A session-token index finds the entry of
//! a client whose NAT gave it a new port after the `KeyReply` without scanning the table.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use super::SecureLink;
use crate::addr_block::same_block;
use crate::version_probe::probe_prefix;

/// A handshake that shows no join within this long is forgotten, in milliseconds.
pub const PENDING_TTL_MS: u64 = 10_000;
/// Handshakes in flight from one IPv4 address or one IPv6 /64, the block one subscriber controls.
pub const MAX_PENDING_PER_IP: usize = 8;
/// Fewest entries a table holds, however small the server.
const MIN_CAPACITY: usize = 64;
/// Default of `ServerConfig::max_handshakes_per_s`.
pub const DEFAULT_HANDSHAKES_PER_S: u32 = 256;

/// One handshake waiting for its join token.
#[derive(Debug)]
pub struct PendingHandshake {
    /// The attempt's request nonce.
    pub client_nonce: u64,
    /// The first Noise message, so a resend gets the stored reply and costs no curve work.
    pub first_message: [u8; 32],
    /// The stored `KeyReply` datagram.
    pub reply: Vec<u8>,
    /// The session keys.
    pub link: SecureLink,
    /// When the cookie was minted (the password nonce is recomputed from it).
    pub minted_ms: u64,
    /// When this entry was created.
    pub created_ms: u64,
}

/// Why a handshake got no table entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingRefusal {
    /// The table is full of live entries.
    Full,
    /// This address block has too many handshakes in flight.
    PerIp,
}

/// Handshakes in flight, by source address.
#[derive(Debug)]
pub struct PendingTable {
    entries: HashMap<SocketAddr, PendingHandshake>,
    /// The address of an entry by its session token. Every value names an entry that holds that
    /// token, so the index never has more rows than `entries`.
    by_token: HashMap<u32, SocketAddr>,
    capacity: usize,
}

impl PendingTable {
    /// A table for a server with `max_peers` peers.
    pub fn new(max_peers: usize) -> Self {
        Self {
            entries: HashMap::new(),
            by_token: HashMap::new(),
            capacity: max_peers.saturating_mul(2).max(MIN_CAPACITY),
        }
    }

    /// Resizes the table for a server with `max_peers` peers. Entries past a smaller capacity
    /// stay until they finish or expire; only new handshakes see the new bound.
    pub fn set_max_peers(&mut self, max_peers: usize) {
        self.capacity = max_peers.saturating_mul(2).max(MIN_CAPACITY);
    }

    /// Entries held.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True with no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The entry for `addr`.
    pub fn get(&self, addr: SocketAddr) -> Option<&PendingHandshake> {
        self.entries.get(&addr)
    }

    /// The entry for `addr`, mutably.
    pub fn get_mut(&mut self, addr: SocketAddr) -> Option<&mut PendingHandshake> {
        self.entries.get_mut(&addr)
    }

    /// Takes the entry for `addr`.
    pub fn remove(&mut self, addr: SocketAddr) -> Option<PendingHandshake> {
        let entry = self.entries.remove(&addr)?;
        self.unindex(entry.link.token(), addr);
        Some(entry)
    }

    /// Drops the index row of `token` if it names `addr` (another entry may hold the same token).
    fn unindex(&mut self, token: u32, addr: SocketAddr) {
        if self.by_token.get(&token) == Some(&addr) {
            self.by_token.remove(&token);
        }
    }

    /// Forgets entries past their lifetime.
    pub fn expire(&mut self, now_ms: u64) {
        self.entries
            .retain(|_, e| now_ms.saturating_sub(e.created_ms) < PENDING_TTL_MS);
        let entries = &self.entries;
        self.by_token
            .retain(|&token, &mut addr| entries.get(&addr).is_some_and(|e| e.link.token() == token));
    }

    /// The address of the entry with session `token` when it is another port of `from`'s IP
    /// (compared in canonical form): the client's NAT moved it after the `KeyReply`. One index
    /// lookup, no scan. The caller must authenticate a record under that entry's keys before it
    /// moves the entry with [`PendingTable::move_entry`].
    pub fn moved_from(&self, from: SocketAddr, token: u32) -> Option<SocketAddr> {
        let addr = *self.by_token.get(&token)?;
        (addr != from
            && addr.ip().to_canonical() == from.ip().to_canonical()
            && self.entries.get(&addr).is_some_and(|e| e.link.token() == token))
        .then_some(addr)
    }

    /// Moves the entry at `from` to `to`. Replaces nothing: false, and no change, when `from` holds
    /// no entry or `to` already holds one.
    pub fn move_entry(&mut self, from: SocketAddr, to: SocketAddr) -> bool {
        if self.entries.contains_key(&to) {
            return false;
        }
        let Some(entry) = self.remove(from) else {
            return false;
        };
        self.insert(to, entry);
        true
    }

    fn held_by_ip(&self, ip: IpAddr, except: SocketAddr) -> usize {
        self.entries
            .keys()
            .filter(|a| same_block(a.ip(), ip) && **a != except)
            .count()
    }

    /// Whether a new entry from `addr` would fit. Checked before any curve work. A full table
    /// still has room for a source prefix (IPv4 /24, IPv6 /56) that holds fewer rows than the
    /// prefix holding the most: [`PendingTable::insert`] then gives it that prefix's oldest row
    /// (SP-48, ADR-10562).
    pub fn has_room(&mut self, addr: SocketAddr, now_ms: u64) -> Result<(), PendingRefusal> {
        if self.held_by_ip(addr.ip(), addr) >= MAX_PENDING_PER_IP {
            return Err(PendingRefusal::PerIp);
        }
        if self.entries.contains_key(&addr) || self.entries.len() < self.capacity {
            return Ok(());
        }
        self.expire(now_ms);
        if self.entries.len() < self.capacity || self.evictable_for(addr.ip()).is_some() {
            Ok(())
        } else {
            Err(PendingRefusal::Full)
        }
    }

    /// [`PendingTable::has_room`] for an address many clients share (a relay, the in-process side
    /// of the socket): the per-address share does not bind it. In a full table where its prefix
    /// already holds the most rows, [`PendingTable::insert_shared`] takes that prefix's oldest
    /// row, so handshakes left half open behind the address cannot keep its other clients out.
    pub(crate) fn has_room_shared(&mut self, addr: SocketAddr, now_ms: u64) -> Result<(), PendingRefusal> {
        if self.entries.contains_key(&addr) || self.entries.len() < self.capacity {
            return Ok(());
        }
        self.expire(now_ms);
        if self.entries.len() < self.capacity || self.evictable_shared(addr.ip()).is_some() {
            Ok(())
        } else {
            Err(PendingRefusal::Full)
        }
    }

    /// The row a newcomer from the shared address `ip` takes in a full table: as
    /// [`Self::evictable_for`], else the oldest row of its own prefix.
    fn evictable_shared(&self, ip: IpAddr) -> Option<SocketAddr> {
        self.evictable_for(ip).or_else(|| {
            let own = probe_prefix(ip);
            self.entries
                .iter()
                .filter(|(a, _)| probe_prefix(a.ip()) == own)
                .min_by_key(|(a, e)| (e.created_ms, **a))
                .map(|(a, _)| *a)
        })
    }

    /// The row a newcomer from `ip` takes in a full table: the oldest row among the source
    /// prefixes holding the most rows, when `ip`'s prefix holds fewer than they do. When several
    /// prefixes tie, the oldest of their rows goes (ties by address), not a row of the lowest
    /// prefix: every IPv4 prefix sorts below every IPv6 one, so a lowest-prefix rule would hand a
    /// source spread over many IPv6 prefixes the newest IPv4 row on every attempt. Two passes over
    /// the table (bounded by its capacity), only when it is full.
    fn evictable_for(&self, ip: IpAddr) -> Option<SocketAddr> {
        let own = probe_prefix(ip);
        let mut counts: HashMap<IpAddr, usize> = HashMap::new();
        for a in self.entries.keys() {
            *counts.entry(probe_prefix(a.ip())).or_insert(0) += 1;
        }
        let own_rows = counts.get(&own).copied().unwrap_or(0);
        let top_rows = counts.values().copied().max()?;
        if own_rows >= top_rows {
            return None;
        }
        self.entries
            .iter()
            .filter(|(a, _)| counts.get(&probe_prefix(a.ip())) == Some(&top_rows))
            .min_by_key(|(a, e)| (e.created_ms, **a))
            .map(|(a, _)| *a)
    }

    /// Stores an entry; a new attempt from one address replaces the old one. In a full table a
    /// new address takes the row [`PendingTable::has_room`] allowed it (the oldest row of the
    /// prefix holding the most), so the table never grows past its capacity.
    pub fn insert(&mut self, addr: SocketAddr, entry: PendingHandshake) {
        if !self.entries.contains_key(&addr)
            && self.entries.len() >= self.capacity
            && let Some(evict) = self.evictable_for(addr.ip())
        {
            self.remove(evict);
        }
        self.store(addr, entry);
    }

    /// [`PendingTable::insert`] for an address [`PendingTable::has_room_shared`] had room for.
    pub(crate) fn insert_shared(&mut self, addr: SocketAddr, entry: PendingHandshake) {
        if !self.entries.contains_key(&addr)
            && self.entries.len() >= self.capacity
            && let Some(evict) = self.evictable_shared(addr.ip())
        {
            self.remove(evict);
        }
        self.store(addr, entry);
    }

    fn store(&mut self, addr: SocketAddr, entry: PendingHandshake) {
        let token = entry.link.token();
        if let Some(old) = self.entries.insert(addr, entry) {
            self.unindex(old.link.token(), addr);
        }
        self.by_token.insert(token, addr);
    }
}

/// Caps the handshakes one second may run, so a flood of valid cookies cannot take the server's
/// time. A fixed one-second window, on the caller's clock.
#[derive(Debug, Clone)]
pub struct HandshakeGovernor {
    per_second: u32,
    second: u64,
    used: u32,
}

impl HandshakeGovernor {
    /// A governor for `per_second` handshakes (`0` = no limit).
    pub fn new(per_second: u32) -> Self {
        Self {
            per_second,
            second: 0,
            used: 0,
        }
    }

    /// Replaces the rate (`0` = no limit); handshakes this second already ran count against it.
    pub fn set_per_second(&mut self, per_second: u32) {
        self.per_second = per_second;
    }

    /// True when another handshake may run at `now_ms`; counts it.
    pub fn try_admit(&mut self, now_ms: u64) -> bool {
        if self.per_second == 0 {
            return true;
        }
        let second = now_ms / 1000;
        if second != self.second {
            self.second = second;
            self.used = 0;
        }
        if self.used >= self.per_second {
            return false;
        }
        self.used += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{ClientHandshake, ServerIdentity, accept_handshake};

    fn entry(identity: &ServerIdentity, nonce: u64, created_ms: u64) -> PendingHandshake {
        entry_with_token(identity, nonce, created_ms, 1)
    }

    fn entry_with_token(
        identity: &ServerIdentity,
        nonce: u64,
        created_ms: u64,
        token: u32,
    ) -> PendingHandshake {
        let hs = ClientHandshake::start(&[1; 32], None).expect("start");
        let (link, reply) = accept_handshake(identity, &[1; 32], hs.message(), token).expect("accept");
        PendingHandshake {
            client_nonce: nonce,
            first_message: *hs.message(),
            reply: reply.to_vec(),
            link,
            minted_ms: created_ms,
            created_ms,
        }
    }

    fn addr(host: u8, port: u16) -> SocketAddr {
        SocketAddr::from(([10, 0, 0, host], port))
    }

    #[test]
    fn one_entry_per_address_and_a_lifetime() {
        let id = ServerIdentity::generate().expect("random");
        let mut t = PendingTable::new(4);
        t.insert(addr(1, 1), entry(&id, 1, 0));
        t.insert(addr(1, 1), entry(&id, 2, 100));
        assert_eq!(t.len(), 1);
        assert_eq!(t.get(addr(1, 1)).map(|e| e.client_nonce), Some(2));
        t.expire(100 + PENDING_TTL_MS - 1);
        assert_eq!(t.len(), 1, "inside the lifetime");
        t.expire(100 + PENDING_TTL_MS);
        assert!(t.is_empty());
    }

    /// A join from another port of the same IP finds its handshake by session token,
    /// only there, and the index follows every insert, move, removal and expiry.
    #[test]
    fn a_moved_port_finds_its_entry_by_token() {
        let id = ServerIdentity::generate().expect("random");
        let mut t = PendingTable::new(4);
        t.insert(addr(1, 1), entry_with_token(&id, 1, 0, 7));
        t.insert(addr(2, 1), entry_with_token(&id, 2, 0, 8));
        assert_eq!(t.moved_from(addr(1, 2), 7), Some(addr(1, 1)));
        assert_eq!(t.moved_from(addr(1, 1), 7), None, "the same address is no move");
        assert_eq!(t.moved_from(addr(3, 1), 7), None, "another IP");
        assert_eq!(t.moved_from(addr(1, 2), 8), None, "another IP's token");
        assert_eq!(t.moved_from(addr(1, 2), 9), None, "an unknown token");
        let mapped: SocketAddr = "[::ffff:10.0.0.1]:2".parse().expect("mapped");
        assert_eq!(t.moved_from(mapped, 7), Some(addr(1, 1)), "canonical IP");
        assert!(!t.move_entry(addr(1, 1), addr(2, 1)), "never replaces an entry");
        assert!(!t.move_entry(addr(1, 9), addr(1, 8)), "nothing to move");
        assert!(t.move_entry(addr(1, 1), addr(1, 2)));
        assert!(t.get(addr(1, 1)).is_none());
        assert_eq!(t.get(addr(1, 2)).map(|e| e.client_nonce), Some(1));
        assert_eq!(
            t.moved_from(addr(1, 3), 7),
            Some(addr(1, 2)),
            "the index followed"
        );
        // A new attempt that replaces an entry drops the old token.
        t.insert(addr(1, 2), entry_with_token(&id, 3, 0, 9));
        assert_eq!(t.moved_from(addr(1, 3), 7), None);
        assert_eq!(t.moved_from(addr(1, 3), 9), Some(addr(1, 2)));
        assert!(t.remove(addr(1, 2)).is_some());
        assert_eq!(t.moved_from(addr(1, 3), 9), None);
        t.expire(PENDING_TTL_MS);
        assert!(t.is_empty());
        assert!(t.by_token.is_empty(), "the index is bounded by the table");
    }

    #[test]
    fn one_ip_cannot_hold_more_than_its_share() {
        let id = ServerIdentity::generate().expect("random");
        let mut t = PendingTable::new(4);
        for port in 0..MAX_PENDING_PER_IP as u16 {
            assert_eq!(t.has_room(addr(1, port), 0), Ok(()));
            t.insert(addr(1, port), entry(&id, 1, 0));
        }
        assert_eq!(t.has_room(addr(1, 999), 0), Err(PendingRefusal::PerIp));
        assert_eq!(t.has_room(addr(1, 0), 0), Ok(()), "replacing its own entry");
        assert_eq!(
            t.has_room(addr(2, 1), 0),
            Ok(()),
            "other addresses are unaffected"
        );
    }

    #[test]
    fn a_full_table_refuses_until_entries_expire() {
        let id = ServerIdentity::generate().expect("random");
        let mut t = PendingTable::new(0);
        for host in 0..=(MIN_CAPACITY / MAX_PENDING_PER_IP) as u8 {
            for port in 0..MAX_PENDING_PER_IP as u16 {
                if t.len() < MIN_CAPACITY {
                    t.insert(addr(host, port), entry(&id, 1, 0));
                }
            }
        }
        assert_eq!(t.len(), MIN_CAPACITY);
        assert_eq!(t.has_room(addr(200, 1), 1), Err(PendingRefusal::Full));
        assert_eq!(
            t.has_room(addr(200, 1), PENDING_TTL_MS),
            Ok(()),
            "expired entries leave"
        );
    }

    /// SP-48 (ADR-10562): the table counted only per address block, so one source prefix with a
    /// block per entry (a /56 holds 256 IPv6 /64s, a /24 256 IPv4 addresses), each with a proved
    /// cookie, held every row for the 10 s lifetime and every other prefix was refused `Full`. A
    /// full table now gives a newcomer from a prefix with fewer rows the oldest row of the prefix
    /// that holds the most, so no prefix keeps another out; a newcomer from the top prefix itself
    /// is still refused.
    #[test]
    fn one_prefix_cannot_lock_other_prefixes_out_of_a_full_table() {
        let id = ServerIdentity::generate().expect("random");
        let mut t = PendingTable::new(0);
        // One IPv6 /56: 256 /64 blocks; eight of them fill the 64 rows, eight ports each.
        let flood = |block: u16, port: u16| -> SocketAddr {
            SocketAddr::new(
                IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 0x77, block, 0, 0, 0, 1)),
                port,
            )
        };
        let mut created = 0;
        'fill: for block in 0..256u16 {
            for port in 0..MAX_PENDING_PER_IP as u16 {
                if t.len() == MIN_CAPACITY {
                    break 'fill;
                }
                assert_eq!(t.has_room(flood(block, port), created), Ok(()));
                t.insert(flood(block, port), entry(&id, 1, created));
                created += 1;
            }
        }
        assert_eq!(t.len(), MIN_CAPACITY);
        // Another /64 of the same /56: the prefix already holds every row.
        assert_eq!(
            t.has_room(flood(200, 1), created),
            Err(PendingRefusal::Full),
            "the top prefix gets no more rows"
        );
        // A client from another prefix is admitted at once, and takes the flood's oldest row.
        let honest = addr(9, 1);
        assert_eq!(
            t.has_room(honest, created),
            Ok(()),
            "another prefix is not locked out"
        );
        t.insert(honest, entry(&id, 2, created));
        assert_eq!(t.len(), MIN_CAPACITY, "still bounded");
        assert!(
            t.get(flood(0, 0)).is_none(),
            "the oldest row of the top prefix left"
        );
        assert_eq!(t.get(honest).map(|e| e.client_nonce), Some(2));
        // A second client of that prefix while the flood still holds more rows: admitted too.
        assert_eq!(t.has_room(addr(9, 2), created), Ok(()));
        t.insert(addr(9, 2), entry(&id, 3, created));
        assert_eq!(t.len(), MIN_CAPACITY);
        assert!(t.by_token.len() <= t.len(), "the index stays bounded");
    }

    /// The fair share converges: with two prefixes asking for rows of a full table, neither ends
    /// above the other by more than one row.
    #[test]
    fn two_prefixes_share_a_full_table_evenly() {
        let id = ServerIdentity::generate().expect("random");
        let mut t = PendingTable::new(0);
        let a = |host: u8, port: u16| SocketAddr::from(([10, 1, 0, host], port));
        let b = |host: u8, port: u16| SocketAddr::from(([10, 2, 0, host], port));
        let mut now = 0;
        for host in 0..=255u8 {
            for port in 0..MAX_PENDING_PER_IP as u16 {
                for at in [a(host, port), b(host, port)] {
                    if t.has_room(at, now).is_ok() {
                        t.insert(at, entry(&id, 1, now));
                    }
                    now += 1;
                }
            }
        }
        let count = |prefix: u8| {
            t.entries
                .keys()
                .filter(|k| matches!(k.ip(), IpAddr::V4(v4) if v4.octets()[1] == prefix))
                .count()
        };
        assert_eq!(t.len(), MIN_CAPACITY);
        assert!(count(1).abs_diff(count(2)) <= 1, "{} vs {}", count(1), count(2));
    }

    /// When several source prefixes tie for the most rows, the row a newcomer takes must be the
    /// oldest of the tied rows. Every IPv4 prefix sorts below every IPv6 one, so breaking the tie
    /// by the smallest prefix would let a source with 64 IPv6 /56s (one /48) and one fresh /56 per
    /// attempt evict the newest IPv4 handshake on every attempt, before it could join.
    #[test]
    fn tied_top_prefixes_give_up_their_oldest_row_not_the_lowest_address() {
        let id = ServerIdentity::generate().expect("random");
        let mut t = PendingTable::new(0);
        let v6 = |net: u16| -> SocketAddr {
            SocketAddr::new(
                IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, net, 0, 0, 0, 0, 1)),
                1,
            )
        };
        let mut now = 0;
        for net in 0..(MIN_CAPACITY as u16 - 1) {
            assert_eq!(t.has_room(v6(net), now), Ok(()));
            t.insert(v6(net), entry(&id, 1, now));
            now += 1;
        }
        let honest = addr(9, 1);
        assert_eq!(t.has_room(honest, now), Ok(()));
        t.insert(honest, entry(&id, 2, now));
        now += 1;
        assert_eq!(t.len(), MIN_CAPACITY);
        let newcomer = v6(1000);
        assert_eq!(t.has_room(newcomer, now), Ok(()));
        t.insert(newcomer, entry(&id, 3, now));
        assert_eq!(t.len(), MIN_CAPACITY);
        assert!(
            t.get(honest).is_some(),
            "the newest row (IPv4) was evicted while older tied rows stayed"
        );
        assert!(t.get(v6(0)).is_none(), "the oldest tied row leaves");
    }

    /// Two IPv4 prefixes tie for the most rows and the higher prefix holds the oldest rows. A
    /// newcomer from a third prefix takes the oldest row of either tied prefix (the higher one's),
    /// not a row of the lower prefix.
    #[test]
    fn tied_prefixes_give_up_rows_oldest_first_whatever_their_address() {
        let id = ServerIdentity::generate().expect("random");
        let mut t = PendingTable::new(0);
        let high = |host: u8| SocketAddr::from(([10, 9, 0, host], 1));
        let low = |host: u8| SocketAddr::from(([10, 1, 0, host], 1));
        let half = (MIN_CAPACITY / 2) as u8;
        let mut now = 0;
        for at in (0..half).map(high).chain((0..half).map(low)) {
            assert_eq!(t.has_room(at, now), Ok(()));
            t.insert(at, entry(&id, 1, now));
            now += 1;
        }
        assert_eq!(t.len(), MIN_CAPACITY);
        let newcomer = SocketAddr::from(([10, 5, 0, 1], 1));
        assert_eq!(t.has_room(newcomer, now), Ok(()));
        t.insert(newcomer, entry(&id, 2, now));
        assert_eq!(t.len(), MIN_CAPACITY);
        assert!(t.get(high(0)).is_none(), "the oldest tied row left");
        assert!(
            (0..half).all(|h| t.get(low(h)).is_some()),
            "the lower, newer prefix keeps its rows"
        );
    }

    #[test]
    fn the_governor_caps_each_second_and_zero_means_no_limit() {
        let mut g = HandshakeGovernor::new(2);
        assert!(g.try_admit(1000));
        assert!(g.try_admit(1500));
        assert!(!g.try_admit(1999));
        assert!(g.try_admit(2000), "a new second");
        let mut open = HandshakeGovernor::new(0);
        assert!((0..10_000).all(|_| open.try_admit(0)));
    }

    #[test]
    fn one_ipv6_block_counts_as_one_source() {
        let ip = |text: &str| text.parse::<IpAddr>().expect("address");
        assert!(same_block(ip("2001:db8:1:2::1"), ip("2001:db8:1:2:ffff::9")));
        assert!(!same_block(ip("2001:db8:1:2::1"), ip("2001:db8:1:3::1")));
        assert!(same_block(ip("::ffff:10.0.0.1"), ip("10.0.0.1")));
        assert!(!same_block(ip("10.0.0.1"), ip("10.0.0.2")));
    }
}
