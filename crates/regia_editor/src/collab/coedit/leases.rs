// SPDX-License-Identifier: MPL-2.0
//! Entity leases and asset path claims on the host's virtual pump clock.
use super::{Refusal, STEPS_PER_SECOND};
use regia_core::id::Guid;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
/// Steps before an ordinary lease expires without traffic.
pub const LEASE_TTL_STEPS: u64 = 30 * STEPS_PER_SECOND;
/// Steps before a gesture lease expires without manipulation.
pub const GESTURE_IDLE_STEPS: u64 = 10 * STEPS_PER_SECOND;
/// Steps of grace after a socket closes or edit scope is revoked.
pub const DISCONNECT_GRACE_STEPS: u64 = 15 * STEPS_PER_SECOND;
/// Maximum combined entity leases and path claims per participant.
pub const MAX_LEASES_PER_PARTICIPANT: usize = 10_000;
/// What a lease or claim protects: an entity GUID, or an asset path for claims (§ 9.3).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseKey {
    /// A persistent entity.
    Entity(Guid),
    /// A project-relative asset path.
    Path(String),
}

/// One lease row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    /// Participant id holding it.
    pub holder: u64,
    /// Step it was granted at.
    pub granted: u64,
    /// Step it expires at unless refreshed.
    pub expires: u64,
    /// A gesture lease (idle release, not refreshed by keepalives).
    pub gesture: bool,
}

/// The lease and claim table: one table, one bound per holder, one expiry pass (§ 7.2, § 9.3).
#[derive(Clone, Debug, Default)]
pub struct LeaseTable {
    leases: BTreeMap<LeaseKey, Lease>,
    counts: HashMap<u64, usize>,
}

impl LeaseTable {
    /// The holder of `key`, if leased.
    #[must_use]
    pub fn holder(&self, key: &LeaseKey) -> Option<u64> {
        self.leases.get(key).map(|l| l.holder)
    }

    /// Leases held by `holder`.
    #[must_use]
    pub fn count(&self, holder: u64) -> usize {
        self.counts.get(&holder).copied().unwrap_or(0)
    }

    /// Every lease, in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&LeaseKey, &Lease)> {
        self.leases.iter()
    }

    /// Number of leases.
    #[must_use]
    pub fn len(&self) -> usize {
        self.leases.len()
    }

    /// `true` when no lease is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.leases.is_empty()
    }

    /// Acquires every key for `holder`, all or nothing, checking keys in sorted order (the
    /// deadlock-free order). Keys the holder already has are refreshed. Returns the newly granted
    /// keys.
    ///
    /// # Errors
    /// `collab_locked` naming the first blocked key and its holder, or `collab_too_many_locks`.
    pub fn acquire(
        &mut self,
        holder: u64,
        keys: &BTreeSet<LeaseKey>,
        step: u64,
        gesture: bool,
    ) -> Result<Vec<LeaseKey>, Refusal> {
        let fresh = self.check(holder, keys)?;
        let ttl = if gesture {
            GESTURE_IDLE_STEPS
        } else {
            LEASE_TTL_STEPS
        };
        for key in keys {
            let lease = self.leases.entry(key.clone()).or_insert(Lease {
                holder,
                granted: step,
                expires: 0,
                gesture,
            });
            // A plain acquire of a held gesture lease turns it into a plain lease, so keepalives
            // refresh it from now on; a gesture acquire never downgrades a plain lease.
            if !gesture {
                lease.gesture = false;
            }
            lease.expires = lease.expires.max(step.saturating_add(ttl));
        }
        *self.counts.entry(holder).or_insert(0) += fresh.len();
        Ok(fresh)
    }

    pub(super) fn get(&self, key: &LeaseKey) -> Option<Lease> {
        self.leases.get(key).copied()
    }

    pub(super) fn check(&self, holder: u64, keys: &BTreeSet<LeaseKey>) -> Result<Vec<LeaseKey>, Refusal> {
        let mut fresh = Vec::new();
        for key in keys {
            match self.leases.get(key) {
                Some(lease) if lease.holder != holder => {
                    return Err(
                        Refusal::new("collab_locked", "Another participant holds a lease.")
                            .with(json!({"key": key, "holder": lease.holder})),
                    );
                }
                Some(_) => {}
                None => fresh.push(key.clone()),
            }
        }
        if self.count(holder) + fresh.len() > MAX_LEASES_PER_PARTICIPANT {
            return Err(Refusal::new(
                "collab_too_many_locks",
                "A participant holds at most 10,000 leases.",
            )
            .with(json!({"held": self.count(holder), "limit": MAX_LEASES_PER_PARTICIPANT})));
        }
        Ok(fresh)
    }

    /// Releases `keys`, all or nothing.
    ///
    /// # Errors
    /// `collab_not_held` when any key is not held by `holder`.
    pub fn release(&mut self, holder: u64, keys: &BTreeSet<LeaseKey>) -> Result<(), Refusal> {
        if let Some(key) = keys.iter().find(|k| self.holder(k) != Some(holder)) {
            return Err(
                Refusal::new("collab_not_held", "The lease is not held by this participant.")
                    .with(json!({"key": key, "holder": self.holder(key)})),
            );
        }
        for key in keys {
            self.remove(key);
        }
        Ok(())
    }

    /// Releases everything `holder` has; returns the released keys.
    pub fn release_all(&mut self, holder: u64) -> Vec<LeaseKey> {
        let keys: Vec<_> = self
            .leases
            .iter()
            .filter(|(_, l)| l.holder == holder)
            .map(|(k, _)| k.clone())
            .collect();
        for key in &keys {
            self.remove(key);
        }
        keys
    }

    /// Extends `holder`'s non-gesture leases to a full TTL from `step`.
    pub fn refresh(&mut self, holder: u64, step: u64) {
        if self.count(holder) == 0 {
            return;
        }
        for lease in self.leases.values_mut() {
            if lease.holder == holder && !lease.gesture {
                lease.expires = lease.expires.max(step.saturating_add(LEASE_TTL_STEPS));
            }
        }
    }

    /// Starts the disconnect grace: every lease of `holder` expires at most
    /// [`DISCONNECT_GRACE_STEPS`] from `step`.
    pub fn orphan(&mut self, holder: u64, step: u64) {
        for lease in self.leases.values_mut() {
            if lease.holder == holder {
                lease.expires = lease.expires.min(step.saturating_add(DISCONNECT_GRACE_STEPS));
            }
        }
    }

    /// Removes every lease whose expiry step has come; returns them.
    pub fn expire(&mut self, step: u64) -> Vec<(LeaseKey, u64)> {
        let gone: Vec<_> = self
            .leases
            .iter()
            .filter(|(_, l)| l.expires <= step)
            .map(|(k, l)| (k.clone(), l.holder))
            .collect();
        for (key, _) in &gone {
            self.remove(key);
        }
        gone
    }

    /// Table rows for the agent and the UI: key, holder and remaining steps.
    #[must_use]
    pub fn rows(&self, step: u64) -> Vec<Value> {
        self.leases
            .iter()
            .map(|(key, lease)| {
                let mut row = match key {
                    LeaseKey::Entity(guid) => json!({"entity": guid.to_string()}),
                    LeaseKey::Path(path) => json!({"path": path}),
                };
                row["holder"] = json!(lease.holder);
                row["remaining_steps"] = json!(lease.expires.saturating_sub(step));
                row["gesture"] = json!(lease.gesture);
                row
            })
            .collect()
    }

    /// Order-independent digest of keys and holders, as `welcome` reports it.
    #[must_use]
    pub fn digest(&self) -> u64 {
        let mut hash = Fnv::default();
        for (key, lease) in &self.leases {
            match key {
                LeaseKey::Entity(guid) => {
                    hash.write(&[0]);
                    hash.write(&guid.0.to_le_bytes());
                }
                LeaseKey::Path(path) => {
                    hash.write(&[1]);
                    hash.write(&(path.len() as u64).to_le_bytes());
                    hash.write(path.as_bytes());
                }
            }
            hash.write(&lease.holder.to_le_bytes());
        }
        hash.0
    }

    pub(super) fn mirror(&mut self, key: LeaseKey, lease: Option<Lease>) {
        self.remove(&key);
        if let Some(lease) = lease {
            *self.counts.entry(lease.holder).or_default() += 1;
            self.leases.insert(key, lease);
        }
    }

    fn remove(&mut self, key: &LeaseKey) {
        if let Some(lease) = self.leases.remove(key)
            && let Some(count) = self.counts.get_mut(&lease.holder)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.counts.remove(&lease.holder);
            }
        }
    }
}

/// FNV-1a, used for digests that must not depend on the process's hash seed.
#[derive(Clone, Copy, Debug)]
pub struct Fnv(pub u64);

impl Default for Fnv {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Fnv {
    /// Mixes bytes in.
    pub fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
}
