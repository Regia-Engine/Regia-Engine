// SPDX-License-Identifier: MPL-2.0
//! Per-source backoff after wrong host passwords (ADR-14597).
//!
//! A host password is a short shared secret, so an online guesser is limited by how often it may
//! ask. Each wrong proof counts against its source's address block ([`crate::addr_block`]: one
//! IPv4 address, or one IPv6 /64, an IPv4-mapped IPv6 address being its IPv4 address). After
//! [`PasswordBackoff::failures_before_delay`] wrong proofs the block waits
//! [`PasswordBackoff::initial_delay_ms`] before its next proof is looked at, and every further wrong
//! proof doubles the wait up to [`PasswordBackoff::max_delay_ms`] (exponential backoff, as in
//! RFC 6298 § 5.5 for retransmission timers). A block with no wrong proof for
//! [`PasswordBackoff::forget_after_ms`] is forgotten, and a right proof forgets it at once.
//!
//! Only proofs the server verified count: the caller records a failure after the handshake cookie
//! proved the source address and the proof was checked, so a forged source address cannot spend
//! another source's allowance. A request that arrives while its block waits is refused without
//! being checked and without touching the wait, so retrying early never extends it.
//!
//! The table holds at most [`PASSWORD_BACKOFF_SOURCES`] blocks. When it is full the forgotten
//! entries go first, then the entry with the fewest failures (the oldest among equals), so many
//! sources with one wrong guess each cannot push out a source that is guessing hard.

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::addr_block::AddrBlock;

/// Most address blocks the backoff table tracks at once.
pub const PASSWORD_BACKOFF_SOURCES: usize = 4_096;

/// How a server slows down a source that keeps sending wrong passwords
/// (`ServerConfig::password_backoff`). Only consulted while a password is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PasswordBackoff {
    /// Wrong passwords a block may send before the first wait (default 5; `0` waits after the
    /// first). The attempt after the last allowed failure waits [`Self::initial_delay_ms`].
    pub failures_before_delay: u32,
    /// The first wait, milliseconds (default 1,000). `0` turns the backoff off: wrong passwords
    /// are still reported, and nobody waits.
    pub initial_delay_ms: u64,
    /// The longest wait, milliseconds (default 60,000). Each wrong password past the allowance
    /// doubles the wait up to this. A value below [`Self::initial_delay_ms`] caps at that.
    pub max_delay_ms: u64,
    /// A block with no wrong password for this long is forgotten, milliseconds (default 600,000),
    /// counted from its last wrong password but never before its wait has ended.
    pub forget_after_ms: u64,
}

impl Default for PasswordBackoff {
    fn default() -> Self {
        Self {
            failures_before_delay: 5,
            initial_delay_ms: 1_000,
            max_delay_ms: 60_000,
            forget_after_ms: 600_000,
        }
    }
}

impl PasswordBackoff {
    /// No waits: wrong passwords are reported and never slowed down.
    pub fn off() -> Self {
        Self {
            initial_delay_ms: 0,
            ..Self::default()
        }
    }

    /// True when wrong passwords lead to waits.
    pub fn is_on(&self) -> bool {
        self.initial_delay_ms > 0
    }

    /// The wait after `failures` wrong passwords, milliseconds: `0` within the allowance, then
    /// the initial delay doubled once per further failure, capped.
    pub fn delay_after(&self, failures: u32) -> u64 {
        let allowance = self.failures_before_delay.max(1);
        if !self.is_on() || failures < allowance {
            return 0;
        }
        let doublings = failures - allowance;
        let cap = self.max_delay_ms.max(self.initial_delay_ms);
        let factor = 1u64.checked_shl(doublings).unwrap_or(u64::MAX);
        self.initial_delay_ms.saturating_mul(factor).min(cap)
    }
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    failures: u32,
    last_failure_ms: u64,
    until_ms: u64,
}

impl Entry {
    fn forgotten(&self, policy: &PasswordBackoff, now_ms: u64) -> bool {
        now_ms >= self.until_ms && now_ms.saturating_sub(self.last_failure_ms) >= policy.forget_after_ms
    }
}

/// What a wrong password did to its block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasswordFailure {
    /// Wrong passwords the block has sent while it was remembered, this one included.
    pub attempts: u32,
    /// How long the block now waits before its next proof is checked, milliseconds (`0`: none).
    pub retry_after_ms: u64,
}

/// The backoff state of every block that sent a wrong password recently.
#[derive(Debug, Clone, Default)]
pub struct PasswordBackoffTable {
    entries: BTreeMap<AddrBlock, Entry>,
    refused_total: u64,
    failures_total: u64,
}

impl PasswordBackoffTable {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Milliseconds `ip`'s block still waits at `now_ms`, or `None` when its next proof may be
    /// checked. A `Some` counts one refusal. A forgotten entry is dropped here.
    pub fn retry_after_ms(&mut self, policy: &PasswordBackoff, ip: IpAddr, now_ms: u64) -> Option<u64> {
        let block = AddrBlock::of(ip);
        let entry = *self.entries.get(&block)?;
        if entry.forgotten(policy, now_ms) {
            self.entries.remove(&block);
            return None;
        }
        if now_ms >= entry.until_ms {
            return None;
        }
        self.refused_total += 1;
        Some(entry.until_ms - now_ms)
    }

    /// Records one verified wrong password from `ip` at `now_ms` and returns the block's count and
    /// wait.
    pub fn note_failure(&mut self, policy: &PasswordBackoff, ip: IpAddr, now_ms: u64) -> PasswordFailure {
        self.failures_total += 1;
        let block = AddrBlock::of(ip);
        let previous = self
            .entries
            .get(&block)
            .filter(|e| !e.forgotten(policy, now_ms))
            .map_or(0, |e| e.failures);
        if !self.entries.contains_key(&block) && self.entries.len() >= PASSWORD_BACKOFF_SOURCES {
            self.make_room(policy, now_ms);
        }
        let failures = previous.saturating_add(1);
        let delay = policy.delay_after(failures);
        self.entries.insert(
            block,
            Entry {
                failures,
                last_failure_ms: now_ms,
                until_ms: now_ms.saturating_add(delay),
            },
        );
        PasswordFailure {
            attempts: failures,
            retry_after_ms: delay,
        }
    }

    /// Forgets `ip`'s block: it proved the password.
    pub fn forget(&mut self, ip: IpAddr) {
        self.entries.remove(&AddrBlock::of(ip));
    }

    /// Forgets every block (the password changed).
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Blocks remembered.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when no block is remembered.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Blocks waiting at `now_ms`.
    pub fn waiting(&self, now_ms: u64) -> usize {
        self.entries.values().filter(|e| now_ms < e.until_ms).count()
    }

    /// Proofs refused unchecked because their block was waiting, since creation.
    pub fn refused_total(&self) -> u64 {
        self.refused_total
    }

    /// Wrong passwords recorded since creation.
    pub fn failures_total(&self) -> u64 {
        self.failures_total
    }

    /// Frees one row of a full table: every forgotten entry, or else the entry with the fewest
    /// failures, the oldest among equals (the block order breaks a remaining tie).
    fn make_room(&mut self, policy: &PasswordBackoff, now_ms: u64) {
        self.entries.retain(|_, e| !e.forgotten(policy, now_ms));
        if self.entries.len() < PASSWORD_BACKOFF_SOURCES {
            return;
        }
        let victim = self
            .entries
            .iter()
            .min_by_key(|(block, e)| (e.failures, e.last_failure_ms, **block))
            .map(|(block, _)| *block);
        if let Some(block) = victim {
            self.entries.remove(&block);
        }
    }
}

/// The backoff as `net.status` reports it for a server (`password_backoff`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordBackoffStatus {
    /// The policy in force.
    pub policy: PasswordBackoff,
    /// Address blocks remembered for wrong passwords.
    pub sources: usize,
    /// Of those, blocks waiting now.
    pub waiting: usize,
    /// Wrong passwords recorded since the server started.
    pub failures_total: u64,
    /// Join attempts refused unchecked because their block was waiting.
    pub refused_total: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().expect("ip")
    }

    #[test]
    fn the_wait_doubles_from_the_allowance_and_caps() {
        let p = PasswordBackoff::default();
        assert_eq!((1..5).map(|n| p.delay_after(n)).max(), Some(0));
        assert_eq!(p.delay_after(5), 1_000);
        assert_eq!(p.delay_after(6), 2_000);
        assert_eq!(p.delay_after(10), 32_000);
        assert_eq!(p.delay_after(11), 60_000);
        assert_eq!(p.delay_after(u32::MAX), 60_000, "no overflow");
        assert_eq!(PasswordBackoff::off().delay_after(50), 0);
        let low_cap = PasswordBackoff {
            max_delay_ms: 10,
            ..p
        };
        assert_eq!(
            low_cap.delay_after(9),
            1_000,
            "a cap below the first wait is the first wait"
        );
        let none_allowed = PasswordBackoff {
            failures_before_delay: 0,
            ..p
        };
        assert_eq!(none_allowed.delay_after(1), 1_000);
    }

    #[test]
    fn early_retries_never_extend_the_wait() {
        let p = PasswordBackoff::default();
        let mut t = PasswordBackoffTable::new();
        let a = ip("192.0.2.7");
        for n in 1..=5 {
            assert_eq!(t.retry_after_ms(&p, a, 0), None);
            assert_eq!(t.note_failure(&p, a, 0).attempts, n);
        }
        for now in (0..1_000).step_by(50) {
            assert_eq!(t.retry_after_ms(&p, a, now), Some(1_000 - now));
        }
        assert_eq!(t.retry_after_ms(&p, a, 1_000), None, "the wait ends on time");
        assert_eq!(t.refused_total(), 20);
        let next = t.note_failure(&p, a, 1_000);
        assert_eq!((next.attempts, next.retry_after_ms), (6, 2_000));
    }

    #[test]
    fn blocks_follow_the_address_block_rules() {
        let p = PasswordBackoff {
            failures_before_delay: 1,
            ..PasswordBackoff::default()
        };
        let mut t = PasswordBackoffTable::new();
        t.note_failure(&p, ip("::ffff:198.51.100.4"), 0);
        assert!(
            t.retry_after_ms(&p, ip("198.51.100.4"), 1).is_some(),
            "mapped form is the v4 host"
        );
        t.note_failure(&p, ip("2001:db8:5:6::1"), 0);
        assert!(
            t.retry_after_ms(&p, ip("2001:db8:5:6:abcd::9"), 1).is_some(),
            "rotating inside the /64 does not escape"
        );
        assert!(
            t.retry_after_ms(&p, ip("2001:db8:5:7::1"), 1).is_none(),
            "the next /64 is another source"
        );
        assert!(
            t.retry_after_ms(&p, ip("198.51.100.5"), 1).is_none(),
            "the next v4 host is another source"
        );
    }

    #[test]
    fn a_quiet_block_is_forgotten_and_a_right_password_forgets_at_once() {
        let p = PasswordBackoff {
            forget_after_ms: 5_000,
            ..PasswordBackoff::default()
        };
        let mut t = PasswordBackoffTable::new();
        let a = ip("203.0.113.1");
        for _ in 0..4 {
            t.note_failure(&p, a, 0);
        }
        assert_eq!(t.note_failure(&p, a, 4_999).attempts, 5);
        assert_eq!(
            t.note_failure(&p, a, 9_999 + 1_000).attempts,
            1,
            "forgotten after a quiet spell"
        );
        let b = ip("203.0.113.2");
        t.note_failure(&p, b, 0);
        t.forget(b);
        assert_eq!(t.note_failure(&p, b, 1).attempts, 1);
        assert_eq!(
            t.note_failure(&p, a, 11_000).attempts,
            2,
            "forgetting b left a alone"
        );
    }

    #[test]
    fn a_wait_longer_than_the_forget_time_still_runs_out() {
        let p = PasswordBackoff {
            failures_before_delay: 1,
            initial_delay_ms: 10_000,
            max_delay_ms: 10_000,
            forget_after_ms: 1_000,
        };
        let mut t = PasswordBackoffTable::new();
        let a = ip("203.0.113.9");
        t.note_failure(&p, a, 0);
        assert_eq!(t.retry_after_ms(&p, a, 5_000), Some(5_000));
        assert_eq!(t.retry_after_ms(&p, a, 10_000), None);
        assert!(t.is_empty(), "forgotten once the wait ended");
    }

    #[test]
    fn a_full_table_drops_the_lightest_source_first() {
        let p = PasswordBackoff::default();
        let mut t = PasswordBackoffTable::new();
        let hard = ip("10.9.9.9");
        for _ in 0..8 {
            t.note_failure(&p, hard, 0);
        }
        for i in 0..PASSWORD_BACKOFF_SOURCES as u32 {
            t.note_failure(&p, IpAddr::from((0x0a00_0000 + i).to_be_bytes()), 1);
        }
        assert_eq!(t.len(), PASSWORD_BACKOFF_SOURCES);
        assert!(t.retry_after_ms(&p, hard, 2).is_some(), "the hard guesser stays");
    }
}
