// SPDX-License-Identifier: MPL-2.0
//! Repeat-offender escalation for a public server (ADR-16173).
//!
//! The per-peer defenses remove a peer that floods ([`crate::DisconnectReason::Flood`]), whose
//! authenticated traffic keeps failing to decode
//! ([`crate::DisconnectReason::MalformedPacket`]), or that breaks the protocol outright
//! ([`crate::DisconnectReason::ProtocolError`]). Without more, the same client joins again at
//! once and repeats: every round costs the server a full key exchange and a seat for the time it
//! takes the per-peer limits to trip.
//!
//! [`AbusePolicy`] counts each such removal as a strike against the peer's address block (one
//! IPv4 address, one IPv6 /64, or one platform peer, [`crate::addr_block`]). After
//! [`AbusePolicy::strikes_before_ban`] strikes within [`AbusePolicy::window_ms`] the server bans
//! the block for [`AbusePolicy::ban_s`] seconds, so the next join is refused with `banned` after
//! its cookie round trip and costs no key exchange. Each further ban of a block the table still
//! remembers doubles the time, up to [`AbusePolicy::max_ban_s`] (exponential backoff, as in
//! RFC 6298 § 5.5).
//!
//! The table holds these bans itself, apart from the host's ban list (ADR-16231): an automatic ban
//! neither replaces a longer ban the host placed in the same block nor takes a place in that
//! bounded list. Its end is on the server's monotonic clock, so a step of the system clock cannot
//! shorten or extend it.
//!
//! Only removals of peers on a sealed link count: the traffic that removed them authenticated
//! under keys only that client holds, so a forged source address cannot earn another source a
//! strike. A relay address and the in-process side of a [`crate::socket::HybridSocket`] are never
//! struck, because many clients share them.
//!
//! The table holds at most [`ABUSE_TRACKED_BLOCKS`] blocks. When it is full the forgotten entries
//! go first, then the entry with the fewest bans and strikes (the oldest among equals), so many
//! one-strike sources cannot push out a source that keeps returning, or a ban in force.

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::addr_block::AddrBlock;

/// Most address blocks the strike table tracks at once.
pub const ABUSE_TRACKED_BLOCKS: usize = 4_096;

/// How a server escalates against an address block whose peers keep being removed for abuse
/// (`ServerConfig::abuse`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AbusePolicy {
    /// Removals for abuse one block may collect within [`Self::window_ms`] before it is banned
    /// (default 3; `0` turns the policy off: removals are still counted, nobody is banned).
    pub strikes_before_ban: u32,
    /// The window strikes are counted in, milliseconds (default 600,000), from the first strike
    /// of the window.
    pub window_ms: u64,
    /// The first ban, seconds (default 300). `0` turns the policy off like
    /// `strikes_before_ban = 0`.
    pub ban_s: u64,
    /// The longest ban, seconds (default 3,600). Each further ban of a remembered block doubles
    /// the previous one up to this. A value below [`Self::ban_s`] caps at that.
    pub max_ban_s: u64,
    /// A block with no strike for this long is forgotten, its ban count included, milliseconds
    /// (default 3,600,000), counted from the end of its last ban: time spent banned is not good
    /// behavior.
    pub forget_after_ms: u64,
}

impl Default for AbusePolicy {
    fn default() -> Self {
        Self {
            strikes_before_ban: 3,
            window_ms: 600_000,
            ban_s: 300,
            max_ban_s: 3_600,
            forget_after_ms: 3_600_000,
        }
    }
}

impl AbusePolicy {
    /// No automatic bans: removals are counted and reported, never escalated.
    pub fn off() -> Self {
        Self {
            strikes_before_ban: 0,
            ..Self::default()
        }
    }

    /// True when enough strikes lead to a ban.
    pub fn is_on(&self) -> bool {
        self.strikes_before_ban > 0 && self.ban_s > 0
    }

    /// The length of a block's ban number `bans` (1 for its first), seconds: the first ban doubled
    /// once per earlier ban, capped.
    pub fn ban_for(&self, bans: u32) -> u64 {
        let doublings = bans.saturating_sub(1);
        let cap = self.max_ban_s.max(self.ban_s);
        let factor = 1u64.checked_shl(doublings).unwrap_or(u64::MAX);
        self.ban_s.saturating_mul(factor).min(cap)
    }
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    strikes: u32,
    window_start_ms: u64,
    last_strike_ms: u64,
    bans: u32,
    /// When the block's last ban ends (`0`: never banned).
    banned_until_ms: u64,
}

impl Entry {
    fn forgotten(&self, policy: &AbusePolicy, now_ms: u64) -> bool {
        let quiet_from = self.last_strike_ms.max(self.banned_until_ms);
        !self.banned(now_ms) && now_ms.saturating_sub(quiet_from) >= policy.forget_after_ms
    }

    fn banned(&self, now_ms: u64) -> bool {
        now_ms < self.banned_until_ms
    }
}

/// What one strike did to its block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbuseStrike {
    /// The block struck.
    pub block: AddrBlock,
    /// Strikes in the block's current window, this one included (`0` after a ban reset them).
    pub strikes: u32,
    /// The ban this strike earned, seconds; `None` when it earned none.
    pub ban_s: Option<u64>,
}

/// The strikes and automatic bans of every block whose peers were removed for abuse recently.
#[derive(Debug, Clone, Default)]
pub struct AbuseTable {
    entries: BTreeMap<AddrBlock, Entry>,
    strikes_total: u64,
    bans_total: u64,
}

impl AbuseTable {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one removal for abuse of a peer at `ip` at `now_ms`, and bans its block when the
    /// strike earned that ([`AbuseStrike::ban_s`]).
    pub fn strike(&mut self, policy: &AbusePolicy, ip: IpAddr, now_ms: u64) -> AbuseStrike {
        self.strikes_total += 1;
        let block = AddrBlock::of(ip);
        let previous = self
            .entries
            .get(&block)
            .filter(|e| !e.forgotten(policy, now_ms))
            .copied();
        if previous.is_none()
            && !self.entries.contains_key(&block)
            && self.entries.len() >= ABUSE_TRACKED_BLOCKS
        {
            self.make_room(policy, now_ms);
        }
        let mut entry = match previous {
            Some(e) if now_ms.saturating_sub(e.window_start_ms) < policy.window_ms => e,
            Some(e) => Entry {
                strikes: 0,
                window_start_ms: now_ms,
                ..e
            },
            None => Entry {
                strikes: 0,
                window_start_ms: now_ms,
                last_strike_ms: now_ms,
                bans: 0,
                banned_until_ms: 0,
            },
        };
        entry.strikes = entry.strikes.saturating_add(1);
        entry.last_strike_ms = now_ms;
        let mut ban_s = None;
        if policy.is_on() && entry.strikes >= policy.strikes_before_ban {
            entry.bans = entry.bans.saturating_add(1);
            entry.strikes = 0;
            entry.window_start_ms = now_ms;
            let seconds = policy.ban_for(entry.bans);
            // A strike during a ban (its peer's removal was already under way) never ends it early.
            entry.banned_until_ms = entry
                .banned_until_ms
                .max(now_ms.saturating_add(seconds.saturating_mul(1_000)));
            ban_s = Some(seconds);
            self.bans_total += 1;
        }
        let strikes = entry.strikes;
        self.entries.insert(block, entry);
        AbuseStrike {
            block,
            strikes,
            ban_s,
        }
    }

    /// Whether `ip`'s block is under an automatic ban at `now_ms`.
    pub fn is_banned(&self, ip: IpAddr, now_ms: u64) -> bool {
        self.entries
            .get(&AddrBlock::of(ip))
            .is_some_and(|e| e.banned(now_ms))
    }

    /// Lifts the automatic ban on `ip`'s block and forgets its strikes and earlier bans; true
    /// when a ban was in force at `now_ms`. Without one, nothing changes.
    pub fn lift(&mut self, ip: IpAddr, now_ms: u64) -> bool {
        self.is_banned(ip, now_ms) && self.entries.remove(&AddrBlock::of(ip)).is_some()
    }

    /// The automatic bans in force at `now_ms`, in address order: each block and the milliseconds
    /// its ban still lasts.
    pub fn banned(&self, now_ms: u64) -> impl Iterator<Item = (AddrBlock, u64)> + '_ {
        self.entries
            .iter()
            .filter(move |(_, e)| e.banned(now_ms))
            .map(move |(block, e)| (*block, e.banned_until_ms - now_ms))
    }

    /// Drops the forgotten entries, then the weakest, until one more fits.
    fn make_room(&mut self, policy: &AbusePolicy, now_ms: u64) {
        self.entries.retain(|_, e| !e.forgotten(policy, now_ms));
        while self.entries.len() >= ABUSE_TRACKED_BLOCKS {
            let weakest = self
                .entries
                .iter()
                .min_by_key(|(_, e)| (e.bans, e.strikes, e.last_strike_ms))
                .map(|(block, _)| *block);
            match weakest {
                Some(block) => {
                    self.entries.remove(&block);
                }
                None => break,
            }
        }
    }

    /// Blocks remembered.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when no block is remembered.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Strikes recorded since creation.
    pub fn strikes_total(&self) -> u64 {
        self.strikes_total
    }

    /// Bans the policy issued since creation.
    pub fn bans_total(&self) -> u64 {
        self.bans_total
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    fn v4(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(203, 0, 113, last))
    }

    #[test]
    fn the_third_strike_in_the_window_bans_and_resets() {
        let policy = AbusePolicy::default();
        let mut table = AbuseTable::new();
        assert_eq!(table.strike(&policy, v4(1), 0).ban_s, None);
        assert_eq!(table.strike(&policy, v4(1), 1_000).ban_s, None);
        let third = table.strike(&policy, v4(1), 2_000);
        assert_eq!(third.ban_s, Some(300));
        assert_eq!(third.strikes, 0);
        assert_eq!(table.bans_total(), 1);
        assert_eq!(table.strikes_total(), 3);
    }

    #[test]
    fn strikes_outside_the_window_start_a_new_one() {
        let policy = AbusePolicy::default();
        let mut table = AbuseTable::new();
        table.strike(&policy, v4(1), 0);
        table.strike(&policy, v4(1), 1_000);
        // The window opened at 0; a strike at its end opens a new window.
        let late = table.strike(&policy, v4(1), policy.window_ms);
        assert_eq!((late.strikes, late.ban_s), (1, None));
    }

    #[test]
    fn repeat_bans_double_up_to_the_cap() {
        let policy = AbusePolicy::default();
        assert_eq!(policy.ban_for(1), 300);
        assert_eq!(policy.ban_for(2), 600);
        assert_eq!(policy.ban_for(3), 1_200);
        assert_eq!(policy.ban_for(5), 3_600);
        assert_eq!(policy.ban_for(u32::MAX), 3_600);
        let mut table = AbuseTable::new();
        let mut bans = Vec::new();
        for i in 0..9u64 {
            if let Some(s) = table.strike(&policy, v4(1), i * 1_000).ban_s {
                bans.push(s);
            }
        }
        assert_eq!(bans, [300, 600, 1_200]);
    }

    #[test]
    fn a_quiet_block_is_forgotten_with_its_bans() {
        let policy = AbusePolicy::default();
        let mut table = AbuseTable::new();
        for i in 0..3 {
            table.strike(&policy, v4(1), i);
        }
        // The ban of the strike at 2 ms ends 300 s later; the quiet time starts there.
        let later = 2 + 300_000 + policy.forget_after_ms;
        for i in 0..2 {
            assert_eq!(table.strike(&policy, v4(1), later + i).ban_s, None);
        }
        // Forgotten: the next ban is a first ban again.
        assert_eq!(table.strike(&policy, v4(1), later + 2).ban_s, Some(300));
    }

    /// The longest ban lasts as long as the default quiet time: measured from the last strike, a
    /// block would be forgotten the moment that ban ends and start again at the shortest one.
    #[test]
    fn time_served_is_not_quiet_time() {
        let policy = AbusePolicy::default();
        let mut table = AbuseTable::new();
        let mut now = 0;
        let mut bans = Vec::new();
        while bans.len() < 8 {
            if let Some(s) = table.strike(&policy, v4(1), now).ban_s {
                bans.push(s);
                // Back at once when the ban ends.
                now += s * 1_000;
                assert!(!table.is_banned(v4(1), now));
                assert!(table.is_banned(v4(1), now - 1));
            }
            now += 1;
        }
        assert_eq!(bans, [300, 600, 1_200, 2_400, 3_600, 3_600, 3_600, 3_600]);
    }

    #[test]
    fn a_ban_holds_for_its_block_until_its_end_or_a_lift() {
        let policy = AbusePolicy::default();
        let mut table = AbuseTable::new();
        for i in 0..3 {
            assert!(!table.is_banned(v4(1), i));
            table.strike(&policy, v4(1), i);
        }
        let end = 2 + 300_000;
        assert!(table.is_banned(v4(1), 2) && table.is_banned(v4(1), end - 1));
        assert!(!table.is_banned(v4(1), end));
        assert!(!table.is_banned(v4(2), 2));
        let listed: Vec<_> = table.banned(100_002).collect();
        assert_eq!(listed, [(AddrBlock::of(v4(1)), 200_000)]);
        assert!(!table.lift(v4(2), 3));
        assert!(table.lift(v4(1), 3));
        assert!(!table.is_banned(v4(1), 3));
        assert!(!table.lift(v4(1), 3), "nothing left to lift");
        // Lifted is forgiven: the next ban is a first ban, after three more strikes.
        assert_eq!(table.strike(&policy, v4(1), 4).ban_s, None);
        assert_eq!(table.strike(&policy, v4(1), 5).ban_s, None);
        assert_eq!(table.strike(&policy, v4(1), 6).ban_s, Some(300));
    }

    /// Strikes of one-time sources fill the table; a ban in force stays.
    #[test]
    fn a_flood_of_one_strike_sources_never_pushes_out_a_ban() {
        let policy = AbusePolicy::default();
        let mut table = AbuseTable::new();
        for i in 0..3 {
            table.strike(&policy, v4(1), i);
        }
        for i in 0..(2 * ABUSE_TRACKED_BLOCKS as u32) {
            table.strike(
                &policy,
                IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + i)),
                3 + u64::from(i),
            );
        }
        assert_eq!(table.len(), ABUSE_TRACKED_BLOCKS);
        assert!(table.is_banned(v4(1), 10_000));
    }

    #[test]
    fn off_counts_and_never_bans() {
        let policy = AbusePolicy::off();
        let mut table = AbuseTable::new();
        for i in 0..10 {
            assert_eq!(table.strike(&policy, v4(1), i).ban_s, None);
        }
        assert_eq!((table.strikes_total(), table.bans_total()), (10, 0));
    }

    #[test]
    fn an_ipv6_block_is_one_slash_64() {
        let policy = AbusePolicy::default();
        let mut table = AbuseTable::new();
        let a = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, 1));
        let b = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 9, 9, 9, 9));
        table.strike(&policy, a, 0);
        table.strike(&policy, b, 1);
        assert_eq!(table.strike(&policy, a, 2).ban_s, Some(300));
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn the_table_is_bounded_and_keeps_a_returning_offender() {
        let policy = AbusePolicy::default();
        let mut table = AbuseTable::new();
        let hard = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0xffff, 0, 0, 0, 0, 1));
        table.strike(&policy, hard, 0);
        table.strike(&policy, hard, 1);
        for i in 0..(ABUSE_TRACKED_BLOCKS as u32 + 100) {
            let ip = IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + i));
            table.strike(&policy, ip, 2 + u64::from(i));
        }
        assert!(table.len() <= ABUSE_TRACKED_BLOCKS);
        assert_eq!(table.strike(&policy, hard, 10_000).ban_s, Some(300));
    }
}
