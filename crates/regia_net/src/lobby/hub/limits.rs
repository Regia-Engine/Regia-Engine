// SPDX-License-Identifier: MPL-2.0
//! Per-address and per-identity request limits for the lobby hub process (NL-06, ADR-8648,
//! ADR-10900).
//!
//! The gate runs before the hub core, so it also runs before member-data limits. Each bucket is a
//! one-second window on the caller's clock. Idle state is reclaimed and the maps are capped, so
//! a scan of addresses cannot grow the process without bound.
//!
//! **Shared addresses (ADR-10900).** Many players can sit behind one address (carrier-grade NAT,
//! a campus, a LAN party). An address's allowance is [`HubLimits::per_address_per_sec`] plus
//! [`HubLimits::per_identity_per_sec`] for every distinct proven player key that made an admitted
//! request from it in the last two seconds (the requesting key counts at once), and never more
//! than [`HubLimits::per_address_ceiling_per_sec`]. Each key keeps its own
//! `per_identity_per_sec` bucket, and requests that prove no key (anonymous sessions, hellos
//! without a proof) share a bucket of their own held to the base, so a single flooding client is
//! held to its key's limit, or to the base when it proves no key, however many players share its
//! address, and cannot spend the share the keyed players behind it brought. A key is only
//! counted after its proof verified against the requesting link, so a flooder raises its address's
//! allowance only by opening more links, which the endpoint caps per address
//! ([`HubLimits::peers_per_address`]) and the ceiling bounds.
//!
//! **Amortized sweeps (ADR-11065).** Dropping idle addresses is a walk over every
//! tracked address. It runs at most once per [`GATE_SWEEP_MS`] of the gate's clock, plus once when a new
//! address meets a full table and some tracked address could have gone idle since the last sweep;
//! the request's own bucket is trimmed on every request. An idle address can so stay in the table
//! up to [`GATE_SWEEP_MS`] longer; it holds no live budget (its stamps are past the window).

use std::collections::{BTreeMap, VecDeque};
use std::net::IpAddr;

use crate::addr_block::AddrBlock;
use crate::crypto::PlayerKey;

use super::HubError;
use super::config::HubLimits;

/// How long a bucket keeps a timestamp, and how long an idle bucket stays in the map.
const WINDOW_MS: u64 = 1_000;
const IDLE_MS: u64 = 2_000;
/// Most addresses remembered at once. New addresses are refused while every bucket is live.
const TRACK_CAP: usize = 4_096;
/// Least gate-clock time between two regular sweeps of the address table (ADR-11065).
pub const GATE_SWEEP_MS: u64 = 250;
/// Most player keys one address counts toward its allowance. A key past this is admitted under
/// the allowance the address already has; it does not raise it.
pub const MAX_KEYS_PER_ADDRESS: usize = 1_024;
/// Most (address, key) entries the gate keeps across every address. Past this, a new key is not
/// counted (the allowance does not grow), so memory stays bounded. Also bounds identity rate
/// windows: a new identity is refused while all those windows still hold spent budget.
pub const MAX_TRACKED_KEYS: usize = 16_384;

/// One address: its admitted request stamps and the proven keys seen behind it.
#[derive(Debug, Clone, Default)]
struct AddressBucket {
    /// Every admitted request (the scaled allowance).
    stamps: VecDeque<u64>,
    /// Admitted requests that proved no key (held to the base on their own).
    anonymous: VecDeque<u64>,
    /// Player key → when its last admitted request from this address was.
    keys: BTreeMap<PlayerKey, u64>,
}

/// The request gate. One per hub process.
#[derive(Debug, Clone)]
pub struct AdmitGate {
    limits: HubLimits,
    addresses: BTreeMap<AddrBlock, AddressBucket>,
    identities: BTreeMap<PlayerKey, VecDeque<u64>>,
    /// `(address, key)` entries across every address bucket.
    tracked_keys: usize,
    /// Earliest possible key expiration after a full-budget sweep. Refreshes may move actual
    /// expiration later; new admissions on the monotonic clock cannot move it earlier.
    keys_expire_after_ms: u64,
    /// Earliest possible end of an identity window's live interval after a capacity sweep.
    identities_expire_after_ms: u64,
    /// The gate clock from which the next regular address sweep runs (ADR-11065).
    next_sweep_ms: u64,
    /// No tracked address can go idle before this, as of the last sweep: a full table sweeps again
    /// only after it.
    addresses_idle_after_ms: u64,
    /// Address sweeps run.
    sweeps: u64,
}

impl Default for AdmitGate {
    fn default() -> Self {
        Self::new(HubLimits::default())
    }
}

impl AdmitGate {
    /// A gate with `limits`.
    #[must_use]
    pub fn new(limits: HubLimits) -> Self {
        Self {
            limits,
            addresses: BTreeMap::new(),
            identities: BTreeMap::new(),
            tracked_keys: 0,
            keys_expire_after_ms: 0,
            identities_expire_after_ms: 0,
            next_sweep_ms: 0,
            addresses_idle_after_ms: 0,
            sweeps: 0,
        }
    }

    /// Address sweeps run so far (ADR-11065: at most one per [`GATE_SWEEP_MS`], plus capacity sweeps).
    #[must_use]
    pub fn sweeps(&self) -> u64 {
        self.sweeps
    }

    /// The configured limits.
    #[must_use]
    pub fn limits(&self) -> HubLimits {
        self.limits
    }

    /// Addresses in the table: those with a live timestamp, and idle ones the next sweep drops
    /// (at most [`GATE_SWEEP_MS`] after they went idle).
    #[must_use]
    pub fn tracked_addresses(&self) -> usize {
        self.addresses.len()
    }

    /// Distinct proven player keys counted behind `addr` (made an admitted request from it in
    /// the last two seconds of the gate's clock, as of its last call).
    #[must_use]
    pub fn keys_behind(&self, addr: IpAddr) -> usize {
        self.addresses
            .get(&AddrBlock::of(addr))
            .map_or(0, |b| b.keys.len())
    }

    /// The requests per second `addr` may make now: the base, plus the per-identity share for
    /// each counted key, at most the ceiling (ADR-10900).
    #[must_use]
    pub fn address_allowance(&self, addr: IpAddr) -> u32 {
        allowance(&self.limits, self.keys_behind(addr))
    }

    /// Admits one request from `addr` under `identity` at `now_ms`.
    ///
    /// `now_ms` is the hub's monotonically nondecreasing clock, shared by every request.
    ///
    /// A missing address skips the address bucket (a peer whose socket has no address yet). A
    /// missing identity skips the identity bucket (a hello that has not proven a key) and does not
    /// raise the address's allowance. Either limit refuses the request; the address limit is
    /// checked first, and a refused request spends neither budget.
    ///
    /// # Errors
    ///
    /// [`HubError::AddressRateLimited`] or [`HubError::IdentityRateLimited`] when a request
    /// exceeds its rate budget, or a new address/identity cannot be tracked without forgetting
    /// live spent budget. Tracking is capped at 4,096 addresses and 16,384 identity windows.
    pub fn admit(
        &mut self,
        addr: Option<IpAddr>,
        identity: Option<&PlayerKey>,
        now_ms: u64,
    ) -> Result<(), HubError> {
        if now_ms >= self.next_sweep_ms {
            self.evict(now_ms);
        }
        self.reclaim_key_capacity(now_ms);
        let limits = self.limits;
        // One IPv6 subscriber has a whole /64 of addresses: the block is what spends the budget.
        let addr = addr.map(AddrBlock::of);
        if let Some(addr) = addr {
            // Preserve live address and anonymous counters at capacity, just as identity
            // counters are preserved below. Refusal spends neither budget (ADR-10944). A full table
            // sweeps first when an address could have gone idle since the last sweep.
            if self.addresses.len() >= TRACK_CAP
                && !self.addresses.contains_key(&addr)
                && now_ms > self.addresses_idle_after_ms
            {
                self.evict(now_ms);
            }
            if self.addresses.len() >= TRACK_CAP && !self.addresses.contains_key(&addr) {
                return Err(HubError::AddressRateLimited);
            }
            let bucket = self.addresses.entry(addr).or_default();
            let keep = now_ms.saturating_sub(IDLE_MS);
            let before = bucket.keys.len();
            bucket.keys.retain(|_, last| *last >= keep);
            self.tracked_keys = self.tracked_keys.saturating_sub(before - bucket.keys.len());
            // The requesting key counts at once: a new player behind a busy address is not held
            // to the allowance of the players already there.
            let counted = bucket.keys.len()
                + usize::from(identity.is_some_and(|k| {
                    !bucket.keys.contains_key(k)
                        && bucket.keys.len() < MAX_KEYS_PER_ADDRESS
                        && self.tracked_keys < MAX_TRACKED_KEYS
                }));
            if !fits(&mut bucket.stamps, now_ms, allowance(&limits, counted))
                || (identity.is_none() && !fits(&mut bucket.anonymous, now_ms, limits.per_address_per_sec))
            {
                return Err(HubError::AddressRateLimited);
            }
        }
        if let Some(identity) = identity {
            self.reclaim_identity_capacity(now_ms);
            // Never forget live spent budget to admit a new identity: that would let a
            // flooding low key repeatedly reset its rate window (ADR-10944).
            if self.identities.len() >= MAX_TRACKED_KEYS && !self.identities.contains_key(identity) {
                return Err(HubError::IdentityRateLimited);
            }
            let window = self.identities.entry(*identity).or_default();
            if !fits(window, now_ms, limits.per_identity_per_sec) {
                return Err(HubError::IdentityRateLimited);
            }
            window.push_back(now_ms);
        }
        if let Some(addr) = addr
            && let Some(bucket) = self.addresses.get_mut(&addr)
        {
            bucket.stamps.push_back(now_ms);
            if identity.is_none() {
                bucket.anonymous.push_back(now_ms);
            }
            if let Some(identity) = identity {
                if let Some(last) = bucket.keys.get_mut(identity) {
                    *last = now_ms;
                } else if bucket.keys.len() < MAX_KEYS_PER_ADDRESS && self.tracked_keys < MAX_TRACKED_KEYS {
                    bucket.keys.insert(*identity, now_ms);
                    self.tracked_keys += 1;
                }
            }
        }
        Ok(())
    }

    // Sweep only under budget pressure, and never repeat a sweep before any surviving key
    // could expire. At most MAX_TRACKED_KEYS entries are visited; live anonymous addresses
    // cannot pin expired keys belonging to unrelated players (ADR-10944).
    fn reclaim_key_capacity(&mut self, now_ms: u64) {
        if self.tracked_keys < MAX_TRACKED_KEYS || now_ms <= self.keys_expire_after_ms {
            return;
        }
        let _span = tracing::trace_span!("hub_reclaim_key_capacity").entered();
        let keep = now_ms.saturating_sub(IDLE_MS);
        let mut earliest = now_ms;
        for bucket in self.addresses.values_mut() {
            let before = bucket.keys.len();
            bucket.keys.retain(|_, last| {
                if *last < keep {
                    return false;
                }
                earliest = earliest.min(*last);
                true
            });
            self.tracked_keys -= before - bucket.keys.len();
        }
        self.keys_expire_after_ms = earliest.saturating_add(IDLE_MS);
    }

    // Identity windows have their own hard memory cap, large enough for every tracked key.
    // Reclaim only fully expired windows, under pressure, with at most one bounded scan before
    // the next possible expiration. Live counters must survive anonymous traffic and churn.
    fn reclaim_identity_capacity(&mut self, now_ms: u64) {
        if self.identities.len() < MAX_TRACKED_KEYS || now_ms <= self.identities_expire_after_ms {
            return;
        }
        let _span = tracing::trace_span!("hub_reclaim_identity_capacity").entered();
        let mut earliest = now_ms;
        self.identities.retain(|_, window| {
            let Some(last) = window.back() else {
                return false;
            };
            if now_ms.saturating_sub(*last) >= WINDOW_MS {
                return false;
            }
            earliest = earliest.min(*last);
            true
        });
        // Unlike allowance keys (inclusive two-second lifetime), a rate stamp expires at
        // exactly WINDOW_MS. Store the final millisecond on which it can still be live.
        self.identities_expire_after_ms = earliest.saturating_add(WINDOW_MS - 1);
    }

    /// Drops every idle address (one walk over the table), and schedules the next regular sweep.
    fn evict(&mut self, now_ms: u64) {
        let _span = tracing::trace_span!("hub_gate_sweep").entered();
        let keep = now_ms.saturating_sub(IDLE_MS);
        let mut dropped_keys = 0usize;
        let mut earliest = u64::MAX;
        // A key's stamp is never newer than its address's newest stamp (both are written by the
        // same admitted request), so a dropped address holds only stale keys.
        self.addresses.retain(|_, bucket| {
            let newest = bucket.stamps.back().copied();
            let live = newest.is_some_and(|t| t >= keep);
            if live {
                earliest = earliest.min(newest.unwrap_or(now_ms));
            } else {
                dropped_keys += bucket.keys.len();
            }
            live
        });
        self.tracked_keys = self.tracked_keys.saturating_sub(dropped_keys);
        self.sweeps += 1;
        self.next_sweep_ms = now_ms.saturating_add(GATE_SWEEP_MS);
        // A live address goes idle once its newest stamp is IDLE_MS old: none before this.
        self.addresses_idle_after_ms = if earliest == u64::MAX {
            now_ms
        } else {
            earliest.saturating_add(IDLE_MS)
        };
    }
}

/// `limits.per_address_per_sec + keys × limits.per_identity_per_sec`, at most the ceiling and
/// never under the base.
fn allowance(limits: &HubLimits, keys: usize) -> u32 {
    let keys = u32::try_from(keys).unwrap_or(u32::MAX);
    let scaled = limits
        .per_address_per_sec
        .saturating_add(keys.saturating_mul(limits.per_identity_per_sec));
    scaled
        .min(limits.per_address_ceiling_per_sec)
        .max(limits.per_address_per_sec)
}

/// Drops stamps older than the window and says whether one more fits under `limit`. Records
/// nothing: the caller pushes the stamp once every bucket admitted the request.
fn fits(window: &mut VecDeque<u64>, now_ms: u64, limit: u32) -> bool {
    while window
        .front()
        .is_some_and(|t| now_ms.saturating_sub(*t) >= WINDOW_MS)
    {
        window.pop_front();
    }
    window.len() < usize::try_from(limit).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u16) -> PlayerKey {
        let mut k = [0u8; 32];
        k[..2].copy_from_slice(&n.to_be_bytes());
        PlayerKey(k)
    }

    /// The allowance is the base plus a share per key, clamped to the ceiling; a ceiling at the
    /// base is v1's flat per-address limit.
    #[test]
    fn allowance_scales_with_keys_up_to_the_ceiling() {
        let limits = HubLimits {
            per_address_per_sec: 30,
            per_identity_per_sec: 20,
            per_address_ceiling_per_sec: 1_000,
            peers_per_address: 64,
            ..HubLimits::default()
        };
        assert_eq!(allowance(&limits, 0), 30);
        assert_eq!(allowance(&limits, 1), 50);
        assert_eq!(allowance(&limits, 40), 830);
        assert_eq!(allowance(&limits, 64), 1_000);
        assert_eq!(allowance(&limits, usize::MAX), 1_000);
        let flat = HubLimits {
            per_address_ceiling_per_sec: 30,
            ..limits
        };
        assert_eq!(allowance(&flat, 40), 30);
    }

    /// Expiry keeps the exact two-second boundary, and a full-budget scan is not repeated
    /// before a surviving key could expire. Anonymous traffic cannot pin its expired keys.
    #[test]
    fn full_key_budget_reclaims_globally_at_the_expiry_boundary() {
        let mut gate = AdmitGate::default();
        for address in 0..16u8 {
            let addr = IpAddr::from([100, 64, 0, address]);
            let keys = (0..MAX_KEYS_PER_ADDRESS)
                .map(|n| (key((usize::from(address) * MAX_KEYS_PER_ADDRESS + n) as u16), 100))
                .collect();
            gate.addresses.insert(
                AddrBlock::of(addr),
                AddressBucket {
                    stamps: VecDeque::from([1_500]),
                    keys,
                    ..AddressBucket::default()
                },
            );
        }
        gate.tracked_keys = MAX_TRACKED_KEYS;
        let new_addr = IpAddr::from([100, 65, 0, 1]);
        let newcomer = key(u16::MAX);
        gate.admit(Some(new_addr), Some(&newcomer), 2_100)
            .expect("at boundary");
        assert_eq!(
            gate.keys_behind(new_addr),
            0,
            "old keys are still live at exactly 2 s"
        );
        assert_eq!(gate.tracked_keys, MAX_TRACKED_KEYS);
        assert_eq!(gate.keys_expire_after_ms, 2_100);
        gate.admit(Some(new_addr), Some(&newcomer), 2_100)
            .expect("same timestamp");
        assert_eq!(gate.keys_expire_after_ms, 2_100);
        gate.admit(Some(new_addr), Some(&newcomer), 2_101)
            .expect("past boundary");
        assert_eq!(gate.keys_behind(new_addr), 1);
        assert_eq!(gate.tracked_keys, 1);
        assert_eq!(gate.address_allowance(new_addr), 50);
        for _ in 0..17 {
            gate.admit(Some(new_addr), Some(&newcomer), 2_101)
                .expect("key budget");
        }
        assert_eq!(
            gate.admit(Some(new_addr), Some(&newcomer), 2_101),
            Err(HubError::IdentityRateLimited)
        );
        assert_eq!(gate.tracked_keys, 1, "a flood never adds allowance");
    }

    /// A pressure sweep preserves a refreshed key among expired keys. Reclaimed capacity
    /// counts a new proven player without increasing the separate anonymous request budget.
    #[test]
    fn capacity_reclamation_preserves_live_keys_and_anonymous_isolation() {
        let mut gate = AdmitGate::default();
        for address in 0..256u16 {
            let [hi, lo] = address.to_be_bytes();
            let addr = IpAddr::from([100, 64, hi, lo]);
            for player in 0..64 {
                gate.admit(Some(addr), Some(&key(address * 64 + player)), 0)
                    .expect("initial proven key");
            }
        }
        let refreshed = IpAddr::from([100, 64, 0, 0]);
        gate.admit(Some(refreshed), Some(&key(0)), 1_500)
            .expect("refresh one key");
        for address in 0..256u16 {
            let [hi, lo] = address.to_be_bytes();
            gate.admit(Some(IpAddr::from([100, 64, hi, lo])), None, 1_500)
                .expect("keep addresses live");
        }
        let newcomer = IpAddr::from([100, 65, 0, 1]);
        let newcomer_key = key(u16::MAX);
        gate.admit(Some(newcomer), Some(&newcomer_key), 2_001)
            .expect("new proven key counts after expired entries are reclaimed");
        assert_eq!(gate.tracked_keys, 2, "only the refreshed and new key remain");
        assert_eq!(gate.keys_behind(refreshed), 1);
        assert_eq!(gate.address_allowance(refreshed), 50);
        assert_eq!(gate.keys_behind(newcomer), 1);
        assert_eq!(gate.address_allowance(newcomer), 50);
        for _ in 0..30 {
            gate.admit(Some(newcomer), None, 2_001).expect("anonymous base");
        }
        assert_eq!(
            gate.admit(Some(newcomer), None, 2_001),
            Err(HubError::AddressRateLimited),
            "anonymous requests cannot spend the proven player's share"
        );
        for _ in 0..19 {
            gate.admit(Some(newcomer), Some(&newcomer_key), 2_001)
                .expect("proven player keeps its remaining budget");
        }
        assert_eq!(gate.tracked_keys, 2);
    }

    /// A key that stops sending stops counting after the idle window, and the gate's key count
    /// follows the drops.
    #[test]
    fn idle_keys_stop_counting() {
        let mut gate = AdmitGate::default();
        let addr = IpAddr::from([100, 64, 0, 9]);
        for n in 0..10 {
            gate.admit(Some(addr), Some(&key(n)), 0).expect("admitted");
        }
        assert_eq!(gate.keys_behind(addr), 10);
        assert_eq!(gate.tracked_keys, 10);
        gate.admit(Some(addr), Some(&key(0)), 2_500).expect("admitted");
        assert_eq!(gate.keys_behind(addr), 1, "only the key that spoke again");
        assert_eq!(gate.tracked_keys, 1);
        gate.admit(Some(IpAddr::from([1, 1, 1, 1])), None, 10_000)
            .expect("other");
        assert_eq!(gate.keys_behind(addr), 0);
        assert_eq!(gate.tracked_keys, 0, "a dropped address releases its keys");
    }

    /// Requests without a key stay at the base even when keyed players raised the address's
    /// allowance: an anonymous flooder cannot spend their share.
    #[test]
    fn anonymous_requests_stay_at_the_base() {
        let mut gate = AdmitGate::default();
        let addr = IpAddr::from([100, 64, 0, 9]);
        for n in 0..40 {
            gate.admit(Some(addr), Some(&key(n)), 0).expect("keyed");
        }
        assert_eq!(gate.address_allowance(addr), 830);
        let admitted = (0..500)
            .filter(|_| gate.admit(Some(addr), None, 10).is_ok())
            .count();
        assert_eq!(admitted, 30, "the base, not the keyed players' share");
        for n in 0..40 {
            gate.admit(Some(addr), Some(&key(n)), 20)
                .expect("the keyed players are not starved");
        }
    }

    /// A refused request spends neither budget and does not add its key.
    #[test]
    fn a_refused_request_spends_nothing() {
        let mut gate = AdmitGate::new(HubLimits {
            per_address_per_sec: 1,
            per_identity_per_sec: 1,
            per_address_ceiling_per_sec: 1,
            peers_per_address: 8,
            ..HubLimits::default()
        });
        let addr = IpAddr::from([10, 0, 0, 1]);
        gate.admit(Some(addr), Some(&key(1)), 0).expect("first");
        assert_eq!(
            gate.admit(Some(addr), Some(&key(2)), 0),
            Err(HubError::AddressRateLimited)
        );
        assert_eq!(gate.keys_behind(addr), 1, "the refused key was not counted");
        let other = IpAddr::from([10, 0, 0, 2]);
        assert_eq!(
            gate.admit(Some(other), Some(&key(1)), 0),
            Err(HubError::IdentityRateLimited)
        );
        assert_eq!(gate.tracked_addresses(), 2);
        assert!(
            gate.addresses
                .get(&AddrBlock::of(other))
                .is_some_and(|b| b.stamps.is_empty())
        );
    }

    fn addr(n: u32) -> IpAddr {
        IpAddr::from((0x6440_0000u32 + n).to_be_bytes())
    }

    /// ADR-11065: a request does not walk the whole address table. 1,000 addresses
    /// each sending once a millisecond for one second of gate clock: the table is swept once per
    /// `GATE_SWEEP_MS`, not twice per request (2,000,000 walks before).
    #[test]
    fn the_address_sweep_is_amortized() {
        let mut gate = AdmitGate::new(HubLimits {
            per_address_per_sec: 2_000,
            per_identity_per_sec: 20,
            per_address_ceiling_per_sec: 2_000,
            peers_per_address: 64,
            ..HubLimits::default()
        });
        let mut admitted = 0u32;
        for now in 0..1_000u64 {
            for n in 0..1_000 {
                if gate.admit(Some(addr(n)), None, now).is_ok() {
                    admitted += 1;
                }
            }
        }
        assert_eq!(admitted, 1_000_000);
        assert!(
            gate.sweeps() <= 1_000 / GATE_SWEEP_MS + 1,
            "{} sweeps in one second",
            gate.sweeps()
        );
        assert_eq!(gate.tracked_addresses(), 1_000);
    }

    /// An idle address leaves the table at the next sweep; a full table of live addresses refuses a
    /// newcomer without sweeping again until one could have gone idle, and a full table of idle ones
    /// takes it at once.
    #[test]
    fn a_full_table_sweeps_only_when_an_address_could_be_idle() {
        let mut gate = AdmitGate::default();
        for n in 0..TRACK_CAP as u32 {
            gate.admit(Some(addr(n)), None, 0).expect("tracked");
        }
        let sweeps = gate.sweeps();
        let newcomer = addr(TRACK_CAP as u32 + 1);
        for _ in 0..1_000 {
            assert_eq!(
                gate.admit(Some(newcomer), None, 100),
                Err(HubError::AddressRateLimited)
            );
        }
        assert!(
            gate.sweeps() <= sweeps + 1,
            "a refused newcomer does not sweep each time"
        );
        // Every address is idle after IDLE_MS: the newcomer gets in.
        gate.admit(Some(newcomer), None, IDLE_MS + 1)
            .expect("the idle table was swept");
        assert_eq!(gate.tracked_addresses(), 1);
        // A live address keeps its budget through sweeps.
        let mut limited = AdmitGate::new(HubLimits {
            per_address_per_sec: 2,
            per_identity_per_sec: 1,
            per_address_ceiling_per_sec: 2,
            peers_per_address: 8,
            ..HubLimits::default()
        });
        let a = addr(1);
        limited.admit(Some(a), None, 0).expect("1");
        limited.admit(Some(a), None, 600).expect("2");
        assert_eq!(
            limited.admit(Some(a), None, 700),
            Err(HubError::AddressRateLimited)
        );
        assert!(limited.sweeps() >= 2, "sweeps ran in between");
    }
}

/// How long one AskReach stamp counts (spec 89 § 16.5).
pub(crate) const ASK_WINDOW_MS: u64 = 10_000;
/// Asks one player key may make inside [`ASK_WINDOW_MS`]. `HubSettings::sanitized` does not raise this.
pub(crate) const ASK_PER_IDENTITY_CAP: u32 = 4;
/// Asks one source address may make inside [`ASK_WINDOW_MS`].
pub(crate) const ASK_PER_ADDRESS_CAP: u32 = 16;
/// Open asks (`Asked` or `Planned`) one player key may hold.
pub(crate) const ASK_INFLIGHT_PER_IDENTITY_CAP: u32 = 2;
/// Open asks the hub may hold.
pub(crate) const ASK_INFLIGHT_HUB_CAP: u32 = 64;

const ASK_IDLE_MS: u64 = 20_000;
const ASK_TRACK_CAP: usize = 4_096;

/// AskReach windows on the hub core (NL-09). Separate from [`AdmitGate`]'s one-second buckets.
///
/// The address window is checked first. A refusal there does not stamp the key. A missing address
/// skips the address window. A missing player key skips the key window. One stamp is recorded per
/// window only when the ask is admitted.
#[derive(Debug, Clone, Default)]
pub(crate) struct AskWindows {
    addresses: BTreeMap<AddrBlock, VecDeque<u64>>,
    keys: BTreeMap<PlayerKey, VecDeque<u64>>,
}

impl AskWindows {
    /// Admits one ask at `now_ms`.
    ///
    /// # Errors
    ///
    /// [`HubError::AskRateLimited`] when the address window or the key window is full, or when a
    /// new address or key finds [`ASK_TRACK_CAP`] windows that all hold a live stamp: forgetting
    /// one would give its spent budget back.
    pub(crate) fn admit(
        &mut self,
        addr: Option<IpAddr>,
        key: Option<PlayerKey>,
        now_ms: u64,
        per_address: u32,
        per_key: u32,
    ) -> Result<(), HubError> {
        let addr = addr.map(AddrBlock::of);
        evict_idle(&mut self.addresses, now_ms, ASK_IDLE_MS);
        evict_idle(&mut self.keys, now_ms, ASK_IDLE_MS);
        if let Some(addr) = addr
            && !(ask_fits(self.addresses.get(&addr), now_ms, per_address)
                && has_window(&mut self.addresses, &addr, now_ms))
        {
            return Err(HubError::AskRateLimited);
        }
        if let Some(key) = key
            && !(ask_fits(self.keys.get(&key), now_ms, per_key) && has_window(&mut self.keys, &key, now_ms))
        {
            return Err(HubError::AskRateLimited);
        }
        if let Some(addr) = addr {
            stamp(self.addresses.entry(addr).or_default(), now_ms);
        }
        if let Some(key) = key {
            stamp(self.keys.entry(key).or_default(), now_ms);
        }
        Ok(())
    }

    /// A rough byte count for [`HubServer::state_bytes`](super::HubServer::state_bytes).
    pub(crate) fn bytes_estimate(&self) -> usize {
        (self.addresses.len() + self.keys.len()) * 48
    }
}

/// Forgets the windows whose last stamp is `idle_ms` old or older.
fn evict_idle<K: Ord>(windows: &mut BTreeMap<K, VecDeque<u64>>, now_ms: u64, idle_ms: u64) {
    windows.retain(|_, window| window.back().is_some_and(|t| now_ms.saturating_sub(*t) < idle_ms));
}

/// Whether `key` has a window or may get one: at [`ASK_TRACK_CAP`] the windows with no live stamp
/// are forgotten first.
fn has_window<K: Ord>(windows: &mut BTreeMap<K, VecDeque<u64>>, key: &K, now_ms: u64) -> bool {
    if windows.len() >= ASK_TRACK_CAP && !windows.contains_key(key) {
        evict_idle(windows, now_ms, ASK_WINDOW_MS);
    }
    windows.len() < ASK_TRACK_CAP || windows.contains_key(key)
}

/// True when `window` holds fewer than `limit` stamps inside the AskReach window. (Named apart from
/// the request gate's `fits`, ADR-11115.)
fn ask_fits(window: Option<&VecDeque<u64>>, now_ms: u64, limit: u32) -> bool {
    let Some(window) = window else {
        return true;
    };
    let live = window
        .iter()
        .filter(|t| now_ms.saturating_sub(**t) < ASK_WINDOW_MS)
        .count();
    live < usize::try_from(limit).unwrap_or(usize::MAX)
}

fn stamp(window: &mut VecDeque<u64>, now_ms: u64) {
    while window
        .front()
        .is_some_and(|t| now_ms.saturating_sub(*t) >= ASK_WINDOW_MS)
    {
        window.pop_front();
    }
    window.push_back(now_ms);
}

#[cfg(test)]
mod block_tests {
    use super::*;

    fn v6(host: u16) -> IpAddr {
        IpAddr::from([0x2001, 0xdb8, 1, 2, 0, 0, 0, host])
    }

    /// Every address of one IPv6 /64 spends one budget, and so do the two spellings of an IPv4
    /// address.
    #[test]
    fn an_address_block_spends_one_request_budget() {
        let mut gate = AdmitGate::default();
        let base = gate.limits().per_address_per_sec;
        for i in 0..base {
            gate.admit(Some(v6(i as u16)), None, 0)
                .expect("inside the budget");
        }
        assert_eq!(
            gate.admit(Some(v6(0xffff)), None, 0),
            Err(HubError::AddressRateLimited)
        );
        let v4 = std::net::Ipv4Addr::new(198, 51, 100, 1);
        for _ in 0..base {
            gate.admit(Some(IpAddr::V4(v4)), None, 0).expect("another block");
        }
        assert_eq!(
            gate.admit(Some(IpAddr::V6(v4.to_ipv6_mapped())), None, 0),
            Err(HubError::AddressRateLimited)
        );
        let mut asks = AskWindows::default();
        for host in 0..3 {
            asks.admit(Some(v6(host)), None, 0, 3, 4)
                .expect("inside the window");
        }
        assert_eq!(
            asks.admit(Some(v6(9)), None, 0, 3, 4),
            Err(HubError::AskRateLimited)
        );
    }

    /// A full table of live ask windows refuses a new source instead of forgetting a spent one.
    /// Windows with no live stamp make room.
    #[test]
    fn a_full_ask_table_keeps_the_spent_windows() {
        let mut asks = AskWindows::default();
        let spent = IpAddr::from([1, 0, 0, 1]);
        asks.admit(Some(spent), None, 0, 1, 4).expect("the only ask");
        for n in 0..ASK_TRACK_CAP as u32 {
            let addr = IpAddr::from((0x0A00_0000 + n).to_be_bytes());
            let _ = asks.admit(Some(addr), None, 1, 1, 4);
        }
        assert_eq!(
            asks.admit(Some(spent), None, 2, 1, 4),
            Err(HubError::AskRateLimited),
            "its budget is still spent"
        );
        assert_eq!(asks.addresses.len(), ASK_TRACK_CAP);
        let newcomer = IpAddr::from([192, 0, 2, 1]);
        asks.admit(Some(newcomer), None, 1 + ASK_WINDOW_MS, 1, 4)
            .expect("spent windows ran out");
    }
}
