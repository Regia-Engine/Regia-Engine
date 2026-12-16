// SPDX-License-Identifier: MPL-2.0
//! The chunk assignment is locked to the output of the dependency walk it replaced (ADR-14182).
//! The closure and follow walks read a dense id-ordered graph, and must place every asset, name
//! every `via` and order every `Shared` list exactly as the per-asset probes did, and count the
//! same work. Pseudo-random registries (scrambled ids, dangling and repeated dependencies,
//! cook-chunk tags), six rule sets and the root evidence of each kind are hashed case by case
//! from the `Debug` text of the whole result, so a change to any placement, any order or any
//! work counter changes a hash.
//!
//! `cargo test -p regia_asset_pipeline --test assign_equivalence`

use std::collections::{BTreeMap, BTreeSet};

use regia_asset::AssetId;
use regia_asset::opaque_blob::COOK_CHUNK_TAG;
use regia_asset::registry::{AssetRegistry, RegistryEntry};
use regia_asset_pipeline::chunks::{ChunkRules, assign_counted, assign_with_roots};
use regia_asset_pipeline::closure_roots::{RootEvidence, RootKind, RootWhy};
use regia_core::id::Guid;

/// Seeds 1..=`SEEDS`, each a registry of `20 + 13 * seed` assets: twelve registries of 33 to 176
/// assets. A wider sweep (seeds to 40, 540 assets) hashes the same way; these are its first twelve.
const SEEDS: u64 = 12;

/// Root evidence variants per seed and rule set.
const ROOT_VARIANTS: u64 = 3;

/// Each seed's ten `assign_counted` cases (five rule sets, startup off and on) folded into one
/// value. Every case of a seed turns its hash by its own amount, so two cases with one output
/// never cancel out.
const LOCKED_PER_SEED: [u64; SEEDS as usize] = [
    0xe258_9ef7_7322_0ea3,
    0x190c_8c4c_24ea_41ba,
    0x6b3b_55fe_2c43_0dc7,
    0x4921_dccb_f012_3a82,
    0xe11e_2ff7_01c5_37b5,
    0xc722_0868_6c20_a17e,
    0xb4d1_2eec_7b99_404e,
    0x9f35_22a4_4a29_a53e,
    0xf435_9f55_b898_a523,
    0x8561_a89a_9886_414c,
    0x2a11_8209_d22b_7790,
    0x79ae_2105_d0c4_1510,
];

/// The twelve per-seed values folded together.
const LOCKED_ALL: u64 = 0xf67d_249a_f53d_8d08;

/// The same case hashes with one turn per rule set, the fold of the scratch check the walk was
/// first compared with: over seeds 1..=40 it is `291a5019cfcdd808`.
const LOCKED_LANE_FOLD: u64 = 0x8262_b1e4_ee1d_cc57;

/// Each seed's eighteen `assign_with_roots` cases (six rule sets, three kinds of root evidence)
/// folded into one value, with a turn per case as above.
const LOCKED_ROOTS_PER_SEED: [u64; SEEDS as usize] = [
    0xde1a_65db_c060_3595,
    0xc03c_c997_9c6d_5c06,
    0xa42e_32ed_2f9a_4c51,
    0x8e3c_7a5d_2b63_ad20,
    0x80c1_7f59_67e7_1927,
    0xe6c7_51df_fccc_e505,
    0x7dbc_a004_8dce_da3c,
    0x9f7e_fa1a_940c_f6bb,
    0x073e_5311_6e54_1b3f,
    0x59fa_e6b1_3af9_15a6,
    0xb671_51f8_9c52_197f,
    0x01eb_4be0_0792_3a1d,
];

/// Include and priority: a `c` chunk of lower priority and an unselected folder `d`.
const ALL_RULES: &str = r#"
[cook.chunks.a]
include = ["a/*.glb"]
priority = 10
[cook.chunks.b]
include = ["b/*.glb"]
priority = 10
[cook.chunks.c]
include = ["c/*.glb"]
priority = 5
"#;

/// `ALL_RULES` with duplicate sharing.
const DUPLICATE_RULES: &str = r#"
[cook.chunks.a]
include = ["a/*.glb"]
priority = 10
[cook.chunks.b]
include = ["b/*.glb"]
priority = 10
[cook.chunks.c]
include = ["c/*.glb"]
priority = 10
[cook.chunk_options]
shared = "duplicate"
"#;

/// A pinned chunk of low priority and a chunk that follows nothing.
const PINNED_RULES: &str = r#"
[cook.chunks.a]
include = ["a/*.glb"]
priority = 3
pin = true
[cook.chunks.b]
include = ["b/*.glb"]
priority = 7
follow = false
[cook.chunks.c]
include = ["c/*.glb"]
priority = 7
[cook.chunk_options]
shared = "duplicate"
"#;

/// Closure content with a level entry glob.
const ENTRY_RULES: &str = r#"
[cook.chunk_options]
content = "closure"
[cook.chunks.level]
entry = ["levels/*.level.ron"]
[cook.chunks.a]
include = ["a/*.glb"]
priority = 4
[cook.chunks.b]
include = ["b/*.glb"]
priority = 4
"#;

/// Closure content with duplicate sharing, one level as the entry and a pinned chunk.
const LEVEL_RULES: &str = r#"
[cook.chunk_options]
content = "closure"
shared = "duplicate"
[cook.chunks.level]
entry = ["levels/l0.level.ron"]
priority = 2
[cook.chunks.c]
include = ["c/*.glb"]
priority = 2
pin = true
[cook.chunks.d]
include = ["d/*.glb"]
priority = 2
"#;

/// Closure content where a second chunk's `entry` glob names a level that was never cooked. The
/// chunks a cook-chunk tag can name (`a`, `b`; `base` exists without a rule) are rules here, so
/// a tagged asset ships instead of failing the assignment.
const RAW_ENTRY_RULES: &str = r#"
[cook.chunk_options]
content = "closure"
[cook.chunks.level]
entry = ["levels/*.level.ron"]
[cook.chunks.side]
entry = ["levels/side_room.level.ron"]
include = ["d/*.glb"]
priority = 4
[cook.chunks.a]
include = ["a/*.glb"]
priority = 4
[cook.chunks.b]
include = ["b/*.glb"]
priority = 6
"#;

/// Closure content with duplicate sharing, one level as the entry, a pinned chunk and the chunks
/// a tag can name.
const LEVEL_FULL_RULES: &str = r#"
[cook.chunk_options]
content = "closure"
shared = "duplicate"
[cook.chunks.level]
entry = ["levels/l0.level.ron"]
priority = 2
[cook.chunks.c]
include = ["c/*.glb"]
priority = 2
pin = true
[cook.chunks.a]
include = ["a/*.glb"]
priority = 5
[cook.chunks.b]
include = ["b/*.glb"]
priority = 5
"#;

/// Closure content with duplicate sharing, two entry globs of which the second names a level that
/// was never cooked, a pinned chunk and the chunks a tag can name.
const TWO_ENTRY_RULES: &str = r#"
[cook.chunk_options]
content = "closure"
shared = "duplicate"
[cook.chunks.level]
entry = ["levels/l0.level.ron", "levels/lobby.level.ron"]
priority = 2
[cook.chunks.c]
include = ["c/*.glb"]
priority = 2
pin = true
[cook.chunks.d]
include = ["d/*.glb"]
priority = 2
[cook.chunks.a]
include = ["a/*.glb"]
priority = 5
[cook.chunks.b]
include = ["b/*.glb"]
priority = 5
"#;

/// The rule sets of the startup cases.
const RULE_SETS: [&str; 5] = [ALL_RULES, DUPLICATE_RULES, PINNED_RULES, ENTRY_RULES, LEVEL_RULES];

/// The rule sets of the root cases. The fourth and sixth declare a chunk whose `entry` glob
/// matches no cooked asset, so the assignment answers `EntryMissing` unless the root evidence
/// says a raw file matched that glob.
const ROOT_RULE_SETS: [&str; 6] = [
    ALL_RULES,
    DUPLICATE_RULES,
    PINNED_RULES,
    RAW_ENTRY_RULES,
    LEVEL_FULL_RULES,
    TWO_ENTRY_RULES,
];

/// A small linear congruential generator: a seed gives the same draws on every run and platform.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Asset `n`'s id: scrambled, so id order differs from creation (and path) order.
fn id(n: u64) -> AssetId {
    AssetId(Guid::from_u128(
        u128::from(n.wrapping_mul(0x9E37_79B9_7F4A_7C15)) | (1 << 100),
    ))
}

/// FNV-1a over the `Debug` text of one result.
fn fnv(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The assets of seed `seed`.
fn assets(seed: u64) -> u64 {
    20 + seed * 13
}

/// `n` assets: three levels, the rest `.glb` files in four folders. Each has 0..6 dependencies
/// drawn from ids up to `n + n / 10`, so some dangle and some repeat; one in forty carries a
/// cook-chunk tag. The three startup ids come from a range that dangles too.
fn registry(seed: u64, n: u64) -> (AssetRegistry, Vec<AssetId>) {
    let mut random = Lcg(seed);
    let folders = ["a", "b", "c", "d"];
    let mut entries = Vec::with_capacity(n as usize);
    for i in 0..n {
        let path = if i < 3 {
            format!("assets/levels/l{i}.level.ron")
        } else {
            format!("assets/{}/x{i}.glb", folders[random.below(4) as usize])
        };
        let degree = random.below(7);
        let mut dependencies = Vec::new();
        for _ in 0..degree {
            // Ids at or past `n` dangle; repeats are kept.
            dependencies.push(id(random.below(n + n / 10)));
        }
        let mut tags = BTreeMap::new();
        if random.below(40) == 0 {
            tags.insert(
                COOK_CHUNK_TAG.to_owned(),
                ["a", "b", "base"][random.below(3) as usize].to_owned(),
            );
        }
        entries.push(RegistryEntry {
            id: id(i),
            path,
            type_path: "t".into(),
            dependencies,
            tags,
            size: 0,
        });
    }
    let startup = (0..3).map(|_| id(random.below(n + 5))).collect();
    (AssetRegistry::from_entries(entries), startup)
}

/// Root evidence `variant` of seed `seed`, as a cook passes it: up to five boot ids (what the
/// cook pins in base), up to nine other cooked roots (shipped, not pinned), and the `entry`
/// globs that matched a raw file alone, present or absent together. The drawn ids dangle as real
/// ones can.
fn roots(seed: u64, variant: u64) -> RootEvidence {
    let n = assets(seed);
    let mut random = Lcg(seed * 101 + variant * 7 + 3);
    let mut cooked = BTreeMap::new();
    for _ in 0..random.below(6) {
        cooked.insert(
            id(random.below(n + n / 10)),
            RootWhy {
                kind: RootKind::StartupLevel,
                declared_by: "[project] startup_level".to_owned(),
                via: None,
                boot: true,
            },
        );
    }
    for _ in 0..random.below(10) {
        cooked
            .entry(id(random.below(n + n / 10)))
            .or_insert_with(|| RootWhy {
                kind: RootKind::Declared,
                declared_by: "[cook.chunks.side] entry[0]".to_owned(),
                via: None,
                boot: false,
            });
    }
    let matched = if random.below(2) == 0 {
        BTreeSet::from([
            "[cook.chunks.level] entry[1]".to_owned(),
            "[cook.chunks.side] entry[0]".to_owned(),
        ])
    } else {
        BTreeSet::new()
    };
    RootEvidence {
        cooked,
        matched,
        ..RootEvidence::default()
    }
}

/// One seed's ten cases: their hashes folded with a turn per case, the same hashes with one turn
/// per rule set, and the line of each case for a failure message.
fn fold_seed(seed: u64) -> (u64, u64, Vec<String>) {
    let (registry, startup) = registry(seed, assets(seed));
    let mut folded = 0u64;
    let mut lane_folded = 0u64;
    let mut lines = Vec::new();
    for (rules_at, toml) in RULE_SETS.iter().enumerate() {
        let rules = ChunkRules::from_manifest_toml(toml).expect("the rule sets parse");
        for (startup_at, startup) in [&startup[..0], &startup[..]].into_iter().enumerate() {
            let out = format!("{:?}", assign_counted(&registry, &rules, startup));
            let hash = fnv(&out);
            let turn = ((seed * 7) as u32 + (rules_at * 2 + startup_at) as u32) % 64;
            folded ^= hash.rotate_left(turn);
            lane_folded ^= hash.rotate_left(((seed * 7 + rules_at as u64) % 64) as u32);
            lines.push(format!(
                "rules {rules_at} startup {} hash {hash:016x} len {}",
                startup.len(),
                out.len()
            ));
        }
    }
    (folded, lane_folded, lines)
}

/// One seed's eighteen root cases: their hashes folded with a turn per case, and the line of
/// each case for a failure message.
fn fold_roots(seed: u64) -> (u64, Vec<String>) {
    let (registry, _) = registry(seed, assets(seed));
    let mut folded = 0u64;
    let mut lines = Vec::new();
    for (rules_at, toml) in ROOT_RULE_SETS.iter().enumerate() {
        let rules = ChunkRules::from_manifest_toml(toml).expect("the rule sets parse");
        for variant in 0..ROOT_VARIANTS {
            let out = format!(
                "{:?}",
                assign_with_roots(&registry, &rules, &roots(seed, variant))
            );
            let hash = fnv(&out);
            let turn = ((seed * 7) as u32 + (rules_at as u64 * ROOT_VARIANTS + variant) as u32) % 64;
            folded ^= hash.rotate_left(turn);
            lines.push(format!(
                "rules {rules_at} roots {variant} hash {hash:016x} len {}",
                out.len()
            ));
        }
    }
    (folded, lines)
}

/// The values as hex, one per line, in the form the locks are written in.
fn hex_list(values: &[u64]) -> String {
    values
        .iter()
        .map(|value| format!("    0x{value:016x}"))
        .collect::<Vec<_>>()
        .join(",\n")
}

/// Fails with the first seed that differs, its cases, and every computed value.
fn check(computed: &[u64], locked: &[u64], cases: &[Vec<String>], what: &str) {
    let Some(at) = computed.iter().zip(locked).position(|(got, want)| got != want) else {
        return;
    };
    panic!(
        "seed {}: {what}\n{}\ncomputed per seed:\n{}",
        at + 1,
        cases[at].join("\n"),
        hex_list(computed)
    );
}

#[test]
fn assign_counted_output_is_locked() {
    let cases: Vec<_> = (1..=SEEDS).map(fold_seed).collect();
    let computed: Vec<u64> = cases.iter().map(|case| case.0).collect();
    let lines: Vec<Vec<String>> = cases.iter().map(|case| case.2.clone()).collect();
    check(
        &computed,
        &LOCKED_PER_SEED,
        &lines,
        "an assignment or a work counter changed",
    );
    let all = computed.iter().fold(0, |all, value| all ^ value);
    assert_eq!(all, LOCKED_ALL, "every seed together");
    let lane_folded = cases.iter().fold(0, |fold, case| fold ^ case.1);
    assert_eq!(lane_folded, LOCKED_LANE_FOLD, "the scratch check's fold");
}

#[test]
fn assign_with_roots_output_is_locked() {
    let cases: Vec<_> = (1..=SEEDS).map(fold_roots).collect();
    let computed: Vec<u64> = cases.iter().map(|case| case.0).collect();
    let lines: Vec<Vec<String>> = cases.iter().map(|case| case.1.clone()).collect();
    check(
        &computed,
        &LOCKED_ROOTS_PER_SEED,
        &lines,
        "an assignment changed under root evidence",
    );
}
