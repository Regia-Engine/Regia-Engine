// SPDX-License-Identifier: MPL-2.0
//! C5 `world_checksum`: a partner game's whole-world checksum rebuilt on
//! [`regia_phys_core::digest::DigestHook`], against the oracle copy in `tests/oracle/world_checksum.rs`.
//!
//! Pins that a game can reproduce its own FNV-1a world word through the digest hook, byte for byte:
//! the tick fed before the entities (as the hook's offset basis), each entity's id from the hook
//! (`DigestIds::U64`) and its fields from the registered writer in ascending id order, then the
//! trailer fed by a writer that continues from the hook's word. The field list and every width in it
//! are test data, the game's choice; the engine keeps none of it.
//!
//! The word is game-facing ([`regia_phys_core::digest`]): it is not the per-tick state hash and it
//! feeds no other golden.
//!
//! A failure is a Regia bug. Re-baselining is a product decision under ADR-14832 and needs a version bump.

// The oracle stays a verbatim copy: items the contract does not call are not dead code to remove.
#[path = "../oracle/world_checksum.rs"]
#[allow(dead_code)]
mod oracle;

use std::collections::BTreeMap;

use oracle::{Entity, World};
use regia_phys_core::digest::{DigestHook, DigestSettings, DigestWriter};
use regia_phys_core::hash::{FloatRule, canonical_f32_bits};
use regia_phys_core::snap::FNV_OFFSET;

use crate::SplitMix64;

const CASES: usize = 100_000;

/// The game's digest context: entities looked up by id.
struct ById(BTreeMap<u64, Entity>);

/// The game's checksum through the digest hook. `bits` is the game's float rule for the fields it
/// feeds as widened bit patterns (the hook's own `f32` feed writes four bytes; this layout writes
/// eight).
fn hook_checksum(world: &World, bits: fn(f32) -> u32) -> u64 {
    let mut head = DigestWriter::new(FNV_OFFSET, FloatRule::Canonical);
    head.u64(world.tick);
    let mut hook: DigestHook<ById> = DigestHook::new(DigestSettings {
        offset_basis: head.finish(),
        ..DigestSettings::default()
    });
    hook.register(move |id, ctx: &ById, w| {
        let e = &ctx.0[&id];
        for c in e.position {
            w.u64(u64::from(bits(c)));
        }
        w.u64(u64::from(bits(e.yaw)));
        w.u64(u64::from(e.health));
        w.u64(u64::from(e.active_weapon_slot));
    });
    let ctx = ById(
        world
            .runtime_entities
            .iter()
            .map(|e| (u64::from(e.entity_id), e.clone()))
            .collect(),
    );
    let ids: Vec<u64> = ctx.0.keys().copied().collect();
    let body = hook
        .digest(&ctx, ids)
        .expect("ids ascend")
        .expect("a writer is registered");

    let mut tail = DigestWriter::new(body, FloatRule::Canonical);
    tail.u64(world.staging_digest);
    for code in world.team_factions {
        tail.u64(u64::from(code));
    }
    for scrap in world.team_scrap {
        tail.u64(u64::from(scrap));
    }
    let mut feet = world.foot_weapon_slot.clone();
    feet.sort_unstable();
    for (id, slot) in feet {
        tail.u64(u64::from(id));
        tail.u64(u64::from(slot));
    }
    for (&id, &team) in &world.hull_build_team {
        tail.u64(u64::from(id));
        tail.u64(u64::from(team));
    }
    tail.finish()
}

/// Edge-case `f32` bit patterns: both zeros, subnormals, the normal limits, infinities and NaNs
/// with assorted signs and payloads.
const F32_EDGES: [u32; 14] = [
    0x0000_0000,
    0x8000_0000,
    0x0000_0001,
    0x8000_0001,
    0x007f_ffff,
    0x0080_0000,
    0x7f7f_ffff,
    0xff7f_ffff,
    0x7f80_0000,
    0xff80_0000,
    0x7f80_0001,
    0x7fc0_0001,
    0xffa0_1234,
    0xffff_ffff,
];

fn float(rng: &mut SplitMix64) -> f32 {
    let r = rng.next_u64();
    match r % 8 {
        0 => f32::from_bits(F32_EDGES[(r >> 8) as usize % F32_EDGES.len()]),
        1 => f32::from_bits((r >> 32) as u32),
        _ => ((r >> 40) as f32 / (1u64 << 24) as f32 - 0.5) * 4_000.0,
    }
}

fn world(rng: &mut SplitMix64) -> World {
    let count = (rng.next_u64() % 9) as usize;
    let mut ids: Vec<u32> = Vec::with_capacity(count);
    while ids.len() < count {
        let id = (rng.next_u64() % 64) as u32
            + if rng.next_u64().is_multiple_of(8) {
                u32::MAX - 63
            } else {
                0
            };
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    let runtime_entities = ids
        .into_iter()
        .map(|entity_id| Entity {
            entity_id,
            position: [float(rng), float(rng), float(rng)],
            yaw: float(rng),
            health: rng.next_u64() as u32 >> (rng.next_u64() % 32),
            active_weapon_slot: (rng.next_u64() % 6) as u8,
        })
        .collect();
    let mut foot_weapon_slot = Vec::new();
    for _ in 0..rng.next_u64() % 4 {
        let id = (rng.next_u64() % 64) as u32;
        if !foot_weapon_slot.iter().any(|(f, _)| *f == id) {
            foot_weapon_slot.push((id, (rng.next_u64() % 4) as u8));
        }
    }
    World {
        tick: rng.next_u64() >> (rng.next_u64() % 64),
        runtime_entities,
        staging_digest: rng.next_u64(),
        team_factions: [0, (rng.next_u64() % 3) as u8, (rng.next_u64() % 3) as u8],
        team_scrap: [rng.next_u64() as u32, rng.next_u64() as u32 % 1000, 0],
        foot_weapon_slot,
        hull_build_team: (0..rng.next_u64() % 3)
            .map(|_| ((rng.next_u64() % 64) as u32, (rng.next_u64() % 3) as u8))
            .collect(),
    }
}

#[test]
fn world_checksum_matches_oracle() {
    let mut rng = SplitMix64::new(0xc5_0001);
    for case in 0..CASES {
        let w = world(&mut rng);
        assert_eq!(
            hook_checksum(&w, canonical_f32_bits),
            oracle::checksum_with_float_bits(&w, oracle::canonical_f32_bits),
            "case {case}: {w:?}"
        );
    }
}

#[test]
fn raw_bits_checksum_matches_oracle() {
    let mut rng = SplitMix64::new(0xc5_0002);
    for case in 0..CASES / 10 {
        let w = world(&mut rng);
        assert_eq!(
            hook_checksum(&w, f32::to_bits),
            oracle::checksum_with_float_bits(&w, f32::to_bits),
            "case {case}"
        );
    }
}

#[test]
fn checksum_float_rule_matches_oracle() {
    let mut rng = SplitMix64::new(0xc5_0003);
    for bits in F32_EDGES {
        let v = f32::from_bits(bits);
        assert_eq!(canonical_f32_bits(v), oracle::canonical_f32_bits(v), "{bits:08x}");
    }
    for _ in 0..CASES {
        let v = f32::from_bits(rng.next_u64() as u32);
        assert_eq!(
            canonical_f32_bits(v),
            oracle::canonical_f32_bits(v),
            "{:08x}",
            v.to_bits()
        );
    }
}

#[test]
fn checksum_ignores_entity_order_zero_sign_and_nan_payload() {
    let mut rng = SplitMix64::new(0xc5_0004);
    for case in 0..1_000 {
        let w = world(&mut rng);
        let mut other = w.clone();
        other.runtime_entities.reverse();
        other.foot_weapon_slot.reverse();
        for e in &mut other.runtime_entities {
            for c in e.position.iter_mut().chain([&mut e.yaw]) {
                if *c == 0.0 {
                    *c = -*c;
                } else if c.is_nan() {
                    // Flip the sign and set the quiet bit: still a NaN, other bits.
                    *c = f32::from_bits((c.to_bits() ^ 0x8000_0000) | 0x0040_0000);
                }
            }
        }
        assert_eq!(
            hook_checksum(&w, canonical_f32_bits),
            hook_checksum(&other, canonical_f32_bits),
            "case {case}"
        );
    }
}

#[test]
fn checksum_moves_with_every_field() {
    let mut rng = SplitMix64::new(0xc5_0005);
    let mut w = world(&mut rng);
    while w.runtime_entities.is_empty() {
        w = world(&mut rng);
    }
    let base = hook_checksum(&w, canonical_f32_bits);
    let nudges: [fn(&mut World); 11] = [
        |w| w.tick ^= 1,
        |w| w.runtime_entities[0].entity_id ^= 0x100,
        |w| w.runtime_entities[0].position[1] = 1.0e6,
        |w| w.runtime_entities[0].yaw = 7.0,
        |w| w.runtime_entities[0].health ^= 1,
        |w| w.runtime_entities[0].active_weapon_slot ^= 1,
        |w| w.staging_digest ^= 1,
        |w| w.team_factions[1] ^= 1,
        |w| w.team_scrap[2] ^= 1,
        |w| w.foot_weapon_slot.push((1_000, 1)),
        |w| {
            w.hull_build_team.insert(1_000, 1);
        },
    ];
    for (i, nudge) in nudges.iter().enumerate() {
        let mut moved = w.clone();
        nudge(&mut moved);
        let want = oracle::checksum_with_float_bits(&moved, oracle::canonical_f32_bits);
        assert_eq!(hook_checksum(&moved, canonical_f32_bits), want, "nudge {i}");
        assert_ne!(want, base, "nudge {i} moves the word");
    }
}
