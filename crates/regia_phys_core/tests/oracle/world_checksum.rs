// SPDX-License-Identifier: MPL-2.0
//! Oracle for compat set C5: a test-only copy of a partner game's whole-world checksum (FNV-1a 64
//! over the tick, every entity's id, position bits, yaw bits, health and weapon slot in id order,
//! then a fixed trailer). `compat_contract::world_checksum` rebuilds the same word through
//! [`regia_phys_core::digest::DigestHook`] and compares the two on seeded worlds.
//!
//! The checksum body is kept as the partner has it: same byte order, same widening of every value
//! to a `u64`, same field order. The partner's runtime state is replaced by [`World`], a flat
//! stand-in holding exactly the fields the checksum reads (test data, not an engine type). Its team
//! arrays hold three entries where the partner's hold five, and the on-foot slots are a `Vec`
//! where the partner's are a map: the trailer is shorter, its rule is the same.

use std::collections::BTreeMap;

/// One entity row as the checksum reads it.
#[derive(Clone, Debug)]
pub struct Entity {
    pub entity_id: u32,
    pub position: [f32; 3],
    pub yaw: f32,
    pub health: u32,
    pub active_weapon_slot: u8,
}

/// The fields the checksum reads, in a flat stand-in for the partner's runtime state.
#[derive(Clone, Debug)]
pub struct World {
    pub tick: u64,
    /// Not sorted by id: the checksum sorts.
    pub runtime_entities: Vec<Entity>,
    pub staging_digest: u64,
    pub team_factions: [u8; 3],
    pub team_scrap: [u32; 3],
    /// Iterated unsorted, then sorted by the checksum.
    pub foot_weapon_slot: Vec<(u32, u8)>,
    /// Iterated in key order.
    pub hull_build_team: BTreeMap<u32, u8>,
}

pub fn checksum_with_float_bits(rs: &World, bits: fn(f32) -> u32) -> u64 {
    let mut rows: Vec<(u32, [u32; 3], u32, u32, u32)> = rs
        .runtime_entities
        .iter()
        .map(|e| {
            let p = e.position;
            (
                e.entity_id,
                [bits(p[0]), bits(p[1]), bits(p[2])],
                bits(e.yaw),
                e.health,
                u32::from(e.active_weapon_slot),
            )
        })
        .collect();
    rows.sort_unstable_by_key(|row| row.0);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |value: u64| {
        for byte in value.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    mix(rs.tick);
    for (id, pos, yaw, health, slot) in rows {
        mix(u64::from(id));
        for c in pos {
            mix(u64::from(c));
        }
        mix(u64::from(yaw));
        mix(u64::from(health));
        mix(u64::from(slot));
    }
    mix(rs.staging_digest);
    for code in rs.team_factions {
        mix(u64::from(code));
    }
    for scrap in rs.team_scrap {
        mix(u64::from(scrap));
    }
    let mut feet: Vec<(u32, u8)> = rs.foot_weapon_slot.to_vec();
    feet.sort_unstable();
    for (id, slot) in feet {
        mix(u64::from(id));
        mix(u64::from(slot));
    }
    for (&id, &team) in &rs.hull_build_team {
        mix(u64::from(id));
        mix(u64::from(team));
    }
    hash
}

/// The partner's float rule for the checksum: zero sign and NaN payload folded away.
pub fn canonical_f32_bits(value: f32) -> u32 {
    let bits = value.to_bits();
    match bits & 0x7fff_ffff {
        0 => 0,
        magnitude if magnitude > 0x7f80_0000 => 0x7fc0_0000,
        _ => bits,
    }
}
