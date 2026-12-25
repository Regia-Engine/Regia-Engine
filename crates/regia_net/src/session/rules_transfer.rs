// SPDX-License-Identifier: MPL-2.0
//! Host-to-client rules transfer types, integrity hashing, and status (ADR-17231).
//!
//! When a client joins a host or the host changes gameplay rules mid-match (rotation, map vote,
//! host edits), the host serializes its resolved gameplay rules as plain canonical bytes and sends
//! them reliably in bounded chunks on the session control stream (`RulesBegin`, `RulesChunk`,
//! `RulesAck`). The client enforces the configured byte cap before allocating, verifies the full
//! 256-bit BLAKE3 payload digest before invoking the game's apply hook, recomputes its local
//! rules hash, and keeps client prediction armed once both hashes agree.

#[cfg(feature = "ecs")]
use regia_ecs::prelude::{Message, Resource, bevy_ecs};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Wire version of the session rules-transfer messages (`RulesBegin`, `RulesChunk`, `RulesAck`)
/// and the optional `Hello` capability trailer (ADR-17231).
pub const RULES_TRANSFER_WIRE_VERSION: u8 = 1;

/// Default maximum payload size accepted or sent in a single rules transfer (1 MiB).
pub const DEFAULT_RULES_TRANSFER_MAX_BYTES: u32 = 1024 * 1024;

/// Hard upper ceiling on [`crate::session::SessionSettings::rules_transfer_max_bytes`] (16 MiB).
pub const MAX_RULES_TRANSFER_CAP_BYTES: u32 = 16 * 1024 * 1024;

/// Maximum payload bytes carried by one `RulesChunk` message (16 KiB).
pub const MAX_RULES_CHUNK_BYTES: usize = 16 * 1024;

/// Trailer tag byte appended after a legacy `Hello` body to advertise rules-transfer support
/// without breaking older clients' `Hello` layout or bumping `SESSION_WIRE_REVISION`.
pub const HELLO_RULES_EXT_TAG: u8 = 0x52;

/// Longest reason text carried by a `RulesAck` message, in bytes.
pub const MAX_RULES_ACK_REASON_BYTES: usize = 256;

/// FNV-1a 64-bit hash over canonical rules bytes (identical to `regia_rules`'s
/// `ResolvedRules::content_hash` over `canonical_bytes()`).
#[must_use]
pub fn rules_bytes_hash(bytes: &[u8]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = FNV_OFFSET;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// 256-bit BLAKE3 digest over canonical rules bytes, verified on the client before any apply hook
/// sees the received payload.
#[must_use]
pub fn rules_payload_digest(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

/// Serialized canonical rules payload supplied by the host for transfer to clients (ADR-17231).
///
/// The payload carries plain data only (no executable code). `rules_hash` is the 64-bit gameplay
/// rules hash compared against the client's recomputed hash after apply (for
/// [`regia_rules::ruleset::ResolvedRules`], `rules_bytes_hash(&bytes) == rules.content_hash()`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulesPayload {
    /// Canonical plain-data bytes of the resolved gameplay rules.
    pub bytes: Vec<u8>,
    /// 64-bit hash of the resolved gameplay rules.
    pub rules_hash: u64,
}

impl RulesPayload {
    /// Builds a payload from canonical bytes, computing `rules_hash` with [`rules_bytes_hash`].
    #[must_use]
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        let rules_hash = rules_bytes_hash(&bytes);
        Self { bytes, rules_hash }
    }

    /// Builds a payload with an explicit 64-bit rules hash (for example when a game combines
    /// hashes across multiple rule layers over the same serialized bytes).
    #[must_use]
    pub fn with_hash(bytes: Vec<u8>, rules_hash: u64) -> Self {
        Self { bytes, rules_hash }
    }

    /// Builds a payload from a [`regia_rules::ruleset::ResolvedRules`] using its canonical bytes
    /// and [`rules_bytes_hash`] (identical to [`regia_rules::ruleset::ResolvedRules::content_hash`]).
    ///
    /// # Errors
    ///
    /// Propagates any canonicalization failure from [`regia_rules::ruleset::ResolvedRules::canonical_bytes`].
    pub fn from_resolved_rules(rules: &regia_rules::ruleset::ResolvedRules) -> Result<Self, String> {
        let bytes = rules.canonical_bytes()?;
        Ok(Self::from_bytes(bytes))
    }

    /// 256-bit BLAKE3 digest of `bytes`.
    #[must_use]
    pub fn digest(&self) -> [u8; 32] {
        rules_payload_digest(&self.bytes)
    }

    /// Byte length of `bytes`.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// True when `bytes` is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// Outcome returned by the game's client-side rules apply hook after receiving integrity-checked
/// plain-data rules bytes from the joined host (ADR-17231).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RulesApplyResult {
    /// The game applied the rules and recomputed its own local 64-bit rules hash.
    Applied {
        /// Recomputed local rules hash after applying the received bytes.
        local_hash: u64,
    },
    /// The game refused to apply the rules (for example missing content or an incompatible rules
    /// schema version). The client stays connected, raises one [`RulesMismatchEvent`], reports
    /// `"rules_mismatch"` in agent status, and keeps the existing prediction fallback.
    Refused {
        /// The client's unchanged local rules hash.
        local_hash: u64,
        /// Stable lowercase reason code explaining the refusal (for example `"missing_content"`).
        reason: String,
    },
}

/// Errors returned when configuring or broadcasting a host rules payload (ADR-17231).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RulesTransferError {
    /// Payload exceeds the configured `session.rules_transfer_max_bytes` cap.
    #[error("rules payload of {len} bytes exceeds the {max}-byte cap")]
    Oversize {
        /// Payload length in bytes.
        len: usize,
        /// Configured cap in bytes.
        max: u32,
    },
    /// A mid-match broadcast named an `apply_tick` already in the past.
    #[error("rules apply_tick {apply_tick} is behind the current sim tick {current_tick}")]
    ApplyTickInPast {
        /// Requested activation tick.
        apply_tick: u64,
        /// Current authoritative sim tick.
        current_tick: u64,
    },
    /// Called on a session that is not hosting.
    #[error("rules broadcast requires a server session")]
    NotServer,
}

/// Synchronization state of host-to-client rules transfer (ADR-17231).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RulesSyncState {
    /// No rules transfer has started in this session.
    #[default]
    Idle,
    /// A rules transfer is in flight or staged for a future `apply_tick`.
    Pending,
    /// Rules were verified, applied, and the client's recomputed hash matches the host's hash.
    Synced,
    /// Rules could not be transferred or applied, or the recomputed hash still differs from the
    /// host's hash. The client stays connected with the existing prediction fallback.
    RulesMismatch,
}

impl RulesSyncState {
    /// Stable lowercase state name used in logs and agent replies.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Pending => "pending",
            Self::Synced => "synced",
            Self::RulesMismatch => "rules_mismatch",
        }
    }
}

/// Live rules-transfer status exposed to game HUDs and agent methods (`net.rules_transfer`,
/// `session.state`, `net.play_feel`; ADR-17231).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ecs", derive(Resource))]
pub struct RulesTransferStatus {
    /// Current synchronization state (`idle`, `pending`, `synced`, `rules_mismatch`).
    pub state: RulesSyncState,
    /// Stable lowercase reason code (`idle`, `transfer_in_progress`, `staged_for_apply_tick`,
    /// `ok`, `corrupt_transfer`, `truncated_transfer`, `oversize_transfer`,
    /// `unsupported_version`, `rules_hash_mismatch`, or the game's refusal reason).
    pub reason: String,
    /// This process's local rules hash, when known.
    pub local_rules_hash: Option<u64>,
    /// The host's rules hash, when known.
    pub remote_rules_hash: Option<u64>,
    /// Identifier of the latest rules transfer (0 before any transfer).
    pub transfer_id: u32,
    /// Bytes received so far for the latest transfer.
    pub bytes_received: u32,
    /// Total bytes declared for the latest transfer.
    pub total_bytes: u32,
    /// Simulation tick the latest transfer applies on (`0` for initial join).
    pub apply_tick: u64,
    /// Rules-transfer wire version advertised by this endpoint (`0` = legacy fallback).
    pub wire_version: u8,
    /// Number of transfers successfully verified and applied with matching hashes.
    pub transfers_completed: u64,
    /// Number of transfers rejected, refused, or mismatched.
    pub transfers_rejected: u64,
}

impl Default for RulesTransferStatus {
    fn default() -> Self {
        Self {
            state: RulesSyncState::Idle,
            reason: "idle".to_owned(),
            local_rules_hash: None,
            remote_rules_hash: None,
            transfer_id: 0,
            bytes_received: 0,
            total_bytes: 0,
            apply_tick: 0,
            wire_version: RULES_TRANSFER_WIRE_VERSION,
            transfers_completed: 0,
            transfers_rejected: 0,
        }
    }
}

/// Typed ECS event emitted once when a rules transfer fails verification, is refused by the game,
/// or leaves the client with a rules hash different from the host's (ADR-17231).
///
/// Emitted once per distinct `(transfer_id, local_hash, remote_hash, reason)` transition — never
/// repeated per tick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ecs", derive(Message))]
pub struct RulesMismatchEvent {
    /// Client's local rules hash.
    pub local_hash: u64,
    /// Host's rules hash.
    pub remote_hash: u64,
    /// Stable lowercase reason code explaining why the rules did not match.
    pub reason: String,
    /// Transfer identifier (`0` when no transfer completed, such as unsupported wire version).
    pub transfer_id: u32,
    /// Simulation tick the transfer targeted (`0` during initial join).
    pub apply_tick: u64,
}

/// A mid-match rules update scheduled to activate on a future simulation tick (ADR-17231).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRulesActivation {
    /// Transfer identifier sent to connected peers.
    pub transfer_id: u32,
    /// Simulation tick at which the new rules activate on host and clients.
    pub apply_tick: u64,
    /// Canonical payload to activate at `apply_tick`.
    pub payload: RulesPayload,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_hash_matches_fnv1a64_and_blake3() {
        let bytes = b"gravity=9.8;speed=12.5".to_vec();
        let payload = RulesPayload::from_bytes(bytes.clone());
        assert_eq!(payload.rules_hash, rules_bytes_hash(&bytes));
        assert_ne!(payload.rules_hash, 0);
        assert_eq!(payload.digest(), *blake3::hash(&bytes).as_bytes());
        assert_eq!(payload.len(), bytes.len());
        assert!(!payload.is_empty());
    }
}
