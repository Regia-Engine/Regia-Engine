// SPDX-License-Identifier: MPL-2.0
//! Compat contract tests (ADR-14832): the bits a partner game's lockstep simulation depends on,
//! pinned against the game's own values or against test-only oracle copies of its code.
//!
//! A failing contract test is a Regia bug, never a test to update. Re-baselining a contract value
//! is a product decision under ADR-14832 and needs a version bump. Every physics change runs these
//! sets as part of its acceptance.
//!
//! # Layout
//!
//! Each crate that owns a set has one test target, `tests/compat_contract/main.rs`, declaring one
//! module per set; fixtures load with `include_str!`. Oracle copies live under `tests/oracle/` and
//! are pulled in with `#[path = "../oracle/<file>.rs"]`. A set lives in the lowest crate whose API it
//! calls: this crate holds only sets that call nothing above `regia_phys_core`, and it takes no
//! dev-dependency for them. The `_matches_oracle` sets compare seeded inputs, including zeros of both
//! signs, subnormals, huge values and, where the function takes them, NaNs: 100,000 per function on
//! scalar inputs (float rules, mixer words, ring pushes, sampling, canonical world checksums),
//! 10,000 on structured ones and secondary variants (serde shapes, row joins, log lines, plan text,
//! system names, log arming, raw-bit checksums) and 2,000 whole system vectors (ADR-14874).
//!
//! # Sets
//!
//! The plan brief column names the physics v2 brief that owns each set; later briefs fill C8-C14.
//!
//! | Id | Test | Crate | Plan brief | Pins |
//! |----|------|-------|------------|------|
//! | C1 | `libm_bare_matches_oracle` | `regia_phys_core` (`tests/libm_bare_matches_oracle.rs`) | 01 | `LibmBare` and the canonical float helpers |
//! | C2 | `hover_vector_1000` | `regia_detsim` | 03 | the 1000-tick hover vector, equal to the partner's hash |
//! | C3 | `hover_step_bit_identical` | `regia_detsim` | 03 | hover step bit-identity and exact-equality properties |
//! | C4 | `system_hash_ring_matches_oracle` | `regia_detsim` | 03 | the per-system desync vector, ring, report and log lines |
//! | C5 | `world_checksum_matches_oracle` | `regia_phys_core` (here) | 03 | a whole-world FNV-1a checksum through `digest::DigestHook` |
//! | C6 | `gallery_floor_*` | `regia_world_geom` | 03 | the gallery floor queries on `regia_world_geom::compat` |
//! | C7 | `float_token_roundtrip` | `regia_world_geom` | 03 | the lockstep float-token text round trip |
//! | C8 | `column_floor_matches_oracle` | `regia_world_geom` | 04 | `ColumnFloor` against the compat column ground, both ground rules, the cell index against the BVH |
//! | C9 | `landing_raw_grid_matches_oracle` | `regia_world_geom` | 05 | landing, ground ray, arc impact and ground burst under `GroundRule::RawGrid`, raw-grid landing bug kept |
//! | C10 | `los_matches_oracle` | `regia_world_geom` | 05 | sampled line of sight, rock between and hidden, ground profiles, ray against segment and hull, shield disc |
//! | C11 | `wall_push_matches_oracle` | `regia_world_geom` | 06 | `DiscWallPush` under its fixture values against the hull ground step, passage confine, ground pass, hull slide and pace clamp; the trait route; bounds applied last |
//! | C12 | `grid_foot_matches_oracle` | `regia_world_geom` | 07 | `GridFootStep`, `SphereBuckets` and `query::free_spot` under their fixture values against the stamped support grid, `resolve_feet`, `slide_move`, `push_circle_out`, `push_out_of_hull_box`, `collide_on_foot`, `floor_y` and free-spot selection |
//! | C13 | `disc_contact_matches_oracle` | `regia_phys_core` (here) | 08 | `DiscPushSolver` with `DiscPushParams::compat_fixture()` and `ResponseRule::Legacy`: positions, velocities and the sorted push and crush records |
//! | C14 | `fixed_chunks_match_oracle`, `fixed_chunks_height_edits_match_oracle` | `regia_phys_core` (here) | 09 | the integer debris chunk step, chunk pass and conversions under `FixedDebrisParams::compat_fixture`, and the integer crater and berm edits on a height grid |
//! | C15 | the existing detsim goldens | `regia_detsim` | 02 | the engine's own determinism goldens |
//!
//! C5's word is game-facing: it is not the per-tick state hash and no other golden reads it.

mod disc_contact;
mod fixed_chunks;
mod world_checksum;

/// SplitMix64, the seeded case generator for this target's sets.
pub(crate) struct SplitMix64(u64);

impl SplitMix64 {
    /// A generator seeded with `seed`.
    pub(crate) const fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// The next word.
    pub(crate) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}
