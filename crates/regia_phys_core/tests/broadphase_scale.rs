// SPDX-License-Identifier: MPL-2.0
//! The deterministic broadphase at scale (ADR-14209): the ordered-pairs contract, the grid against the
//! all-pairs oracle on the 900-body mixed crowd, grids kept out of snapshots and hashes, and the
//! Strict goldens of the crowd step.

use regia_phys_core::StateHash;
use regia_phys_core::broadphase::{AllPairs, BroadBody, Broadphase, DetBroadphase, FloorRule};
use regia_phys_core::crowd::{BodyKind, CrowdConfig, CrowdConfigError, MixedCrowd};
use regia_phys_core::state::{restore, snapshot};

/// The crowd's state hash after 1, 60, 300 and 600 grid steps of the default config. Locked from
/// x86-64 and aarch64; every Strict target must print the same words.
const GOLDEN: [(u32, u64); 4] = [
    (1, 0xf00a_419d_d8ec_6d16),
    (60, 0xdff7_8c09_57bd_1977),
    (300, 0xe06c_b0d5_733d_ffef),
    (600, 0x821a_baca_2e97_d821),
];

/// The contact total after 600 steps of the default config (locked with `GOLDEN`).
const GOLDEN_CONTACTS: u64 = 214_663;

fn crowd() -> MixedCrowd {
    MixedCrowd::new(CrowdConfig::default()).expect("default config is valid")
}

#[test]
fn default_crowd_mixes_every_class_the_grid_handles() {
    let mut c = crowd();
    assert_eq!(c.bodies().len(), 900);
    let count = |k: BodyKind| c.rows().iter().filter(|r| r.kind == k).count();
    assert_eq!(count(BodyKind::Player), 40);
    for kind in [
        BodyKind::Infantry,
        BodyKind::Vehicle,
        BodyKind::Deck,
        BodyKind::Tunnel,
        BodyKind::Structure,
        BodyKind::Pooled,
    ] {
        assert!(count(kind) > 0, "{kind:?} missing from the mix");
    }
    let structures = count(BodyKind::Structure);
    let pooled = count(BodyKind::Pooled);
    c.step();
    let stats = c.grid_stats();
    assert_eq!(stats.bodies, 900);
    assert_eq!(stats.large, structures, "structures live in the large list");
    assert_eq!(stats.outliers, pooled, "the pool lives in the outlier list");
    assert_eq!(stats.non_finite, 0);
    assert!(stats.contacts > 0, "the crowd is in contact");
    assert!(
        stats.candidates < 900 * 899 / 2 / 20,
        "the grid prunes: {stats:?}"
    );
}

#[test]
fn grid_step_matches_the_all_pairs_oracle_bit_for_bit() {
    let mut grid = crowd();
    let mut oracle = crowd();
    for t in 0..90 {
        grid.step();
        oracle.step_reference();
        assert_eq!(grid.state_hash(), oracle.state_hash(), "diverged at tick {t}");
    }
    assert_eq!(grid.contacts(), oracle.contacts());
    assert!(grid.contacts() > 0);
}

#[test]
fn pairs_come_in_ascending_order_from_every_broadphase() {
    let mut c = crowd();
    for _ in 0..45 {
        c.step();
    }
    let mut bodies: Vec<BroadBody> = c.bodies().to_vec();
    let config = CrowdConfig::default().broadphase();
    let mut from_grid = Vec::new();
    let mut from_oracle = Vec::new();
    DetBroadphase::new(config).pairs(&mut bodies, &mut from_grid);
    AllPairs::new(config.floor_rule).pairs(&mut bodies, &mut from_oracle);
    assert!(!from_grid.is_empty());
    assert_eq!(from_grid, from_oracle);
    assert!(from_grid.windows(2).all(|w| w[0] < w[1]), "pairs strictly ascend");
    assert!(from_grid.iter().all(|&(a, b)| a < b));
    assert_eq!(bodies.as_slice(), c.bodies(), "pairs moves no body");
}

#[test]
fn floors_separate_the_deck_and_the_tunnel_from_the_ground() {
    let mut c = crowd();
    for _ in 0..30 {
        c.step();
    }
    let mut bodies = c.bodies().to_vec();
    let mut banded = Vec::new();
    let mut blind = Vec::new();
    AllPairs::new(FloorRule::Bands).pairs(&mut bodies, &mut banded);
    AllPairs::new(FloorRule::Never).pairs(&mut bodies, &mut blind);
    assert!(
        blind.len() > banded.len(),
        "some overlaps are on different floors"
    );
    let rows = c.rows();
    for &(a, b) in &banded {
        let (ka, kb) = (rows[a as usize].kind, rows[b as usize].kind);
        let deck = |k| k == BodyKind::Deck;
        let tunnel = |k| k == BodyKind::Tunnel;
        assert!(deck(ka) == deck(kb) || ka == BodyKind::Structure || kb == BodyKind::Structure);
        assert!(
            tunnel(ka) == tunnel(kb),
            "tunnel ({a}, {b}) touched another floor"
        );
    }
}

#[test]
fn grid_is_not_part_of_the_snapshot_or_the_hash() {
    let mut warm = crowd();
    for _ in 0..50 {
        warm.step();
    }
    // A cold crowd with the same state: restored from the snapshot, its grid never ran.
    let bytes = snapshot(&warm, u64::from(warm.tick())).expect("snapshot");
    let (tick, mut cold): (u64, MixedCrowd) = restore(&bytes).expect("restore");
    assert_eq!(tick, 50);
    assert_eq!(
        cold.grid_stats().cells,
        0,
        "a restored crowd starts with a fresh grid"
    );
    assert_eq!(cold.state_hash(), warm.state_hash());
    assert_eq!(
        snapshot(&cold, 50).expect("snapshot"),
        bytes,
        "the warm grid adds no byte"
    );
    for t in 0..50 {
        warm.step();
        cold.step();
        assert_eq!(
            cold.state_hash(),
            warm.state_hash(),
            "resume diverged at tick {t}"
        );
    }
    // A crowd stepped by the oracle never fills its grid, and still hashes alike.
    let mut oracle = crowd();
    for _ in 0..100 {
        oracle.step_reference();
    }
    assert_eq!(oracle.grid_stats().cells, 0);
    assert_eq!(oracle.state_hash(), warm.state_hash());
    assert_eq!(
        snapshot(&oracle, 100).expect("snapshot"),
        snapshot(&warm, 100).expect("snapshot")
    );
}

#[test]
fn restore_refuses_a_corrupt_crowd() {
    let c = crowd();
    let mut bytes = snapshot(&c, 0).expect("snapshot");
    // The body count follows the fixed header and config; truncating the tail must fail cleanly.
    bytes.truncate(bytes.len() - 7);
    assert!(restore::<MixedCrowd>(&bytes).is_err());
}

#[test]
fn config_ranges_are_checked() {
    let ok = CrowdConfig::default();
    assert_eq!(ok.validate(), Ok(()));
    for bad in [
        CrowdConfig {
            entities: 23,
            players: 0,
            ..ok
        },
        CrowdConfig { players: 901, ..ok },
        CrowdConfig {
            half_extent: f32::NAN,
            ..ok
        },
        CrowdConfig {
            half_extent: 8.0,
            ..ok
        },
        CrowdConfig {
            recycle_interval: 0,
            ..ok
        },
    ] {
        assert_eq!(MixedCrowd::new(bad).err(), Some(CrowdConfigError), "{bad:?}");
    }
}

#[test]
fn crowd_step_goldens() {
    let mut c = crowd();
    let mut got = Vec::new();
    for &(at, _) in &GOLDEN {
        while c.tick() < at {
            c.step();
        }
        got.push((at, c.state_hash()));
    }
    for (at, hash) in &got {
        println!("crowd golden: tick {at} hash {hash:#018x}");
    }
    println!("crowd golden: contacts {}", c.contacts());
    assert_eq!(got.as_slice(), GOLDEN.as_slice(), "crowd step bits moved");
    assert_eq!(c.contacts(), GOLDEN_CONTACTS);
}

#[test]
fn empty_and_single_body_slices_produce_no_pairs() {
    let config = CrowdConfig::default().broadphase();
    let mut grid = DetBroadphase::new(config);
    let mut oracle = AllPairs::new(config.floor_rule);
    let mut out_grid = vec![(9, 9)];
    let mut out_oracle = vec![(9, 9)];

    let mut empty: Vec<BroadBody> = Vec::new();
    grid.pairs(&mut empty, &mut out_grid);
    oracle.pairs(&mut empty, &mut out_oracle);
    assert!(out_grid.is_empty());
    assert!(out_oracle.is_empty());

    let mut single = vec![BroadBody::new([1.0, 0.0, -2.0], 0.5, [0.0, 2.0])];
    grid.pairs(&mut single, &mut out_grid);
    oracle.pairs(&mut single, &mut out_oracle);
    assert!(out_grid.is_empty());
    assert!(out_oracle.is_empty());
}

#[test]
fn grid_and_oracle_match_under_every_floor_rule_and_cell_size() {
    let mut base = CrowdConfig {
        entities: 180,
        players: 12,
        ..CrowdConfig::default()
    };
    base.half_extent = 48.0;
    let mut c = MixedCrowd::new(base).expect("valid config");
    for _ in 0..20 {
        c.step();
    }
    for rule in [FloorRule::Bands, FloorRule::UndergroundOnly, FloorRule::Never] {
        let mut oracle_bodies = c.bodies().to_vec();
        let mut want = Vec::new();
        AllPairs::new(rule).pairs(&mut oracle_bodies, &mut want);
        for cell_size in [1.0_f32, 4.0, 32.0] {
            let mut grid_bodies = c.bodies().to_vec();
            let mut got = Vec::new();
            let cfg = regia_phys_core::broadphase::BroadphaseConfig {
                cell_size,
                floor_rule: rule,
                ..base.broadphase()
            };
            DetBroadphase::new(cfg).pairs(&mut grid_bodies, &mut got);
            assert_eq!(
                got, want,
                "pairs differed for rule={rule:?} cell_size={cell_size}"
            );
        }
    }
}

#[test]
fn cell_size_never_changes_crowd_step_bits() {
    let cfg = CrowdConfig {
        entities: 160,
        players: 10,
        half_extent: 48.0,
        ..CrowdConfig::default()
    };
    let mut reference = MixedCrowd::new(cfg).expect("valid");
    let mut fine = MixedCrowd::new(cfg).expect("valid");
    let mut coarse = MixedCrowd::new(cfg).expect("valid");
    let mut fine_grid = DetBroadphase::new(regia_phys_core::broadphase::BroadphaseConfig {
        cell_size: 1.5,
        ..cfg.broadphase()
    });
    let mut coarse_grid = DetBroadphase::new(regia_phys_core::broadphase::BroadphaseConfig {
        cell_size: 24.0,
        ..cfg.broadphase()
    });
    for t in 0..40 {
        reference.step_reference();
        fine.step_with(&mut fine_grid);
        coarse.step_with(&mut coarse_grid);
        assert_eq!(fine.state_hash(), reference.state_hash(), "fine tick {t}");
        assert_eq!(coarse.state_hash(), reference.state_hash(), "coarse tick {t}");
    }
}

#[test]
fn state_hash_for_broad_body_and_config_is_canonical_and_sensitive() {
    let a = BroadBody::new([0.0, -0.0, 3.0], 1.0, [0.0, 2.0]);
    let b = BroadBody::new([-0.0, 0.0, 3.0], 1.0, [-0.0, 2.0]);
    assert_eq!(a.state_hash(), b.state_hash(), "-0.0 folds to +0.0");

    let mut underground = a;
    underground.underground = true;
    assert_ne!(a.state_hash(), underground.state_hash());

    let cfg_bands = regia_phys_core::broadphase::BroadphaseConfig::default();
    let cfg_under = regia_phys_core::broadphase::BroadphaseConfig {
        floor_rule: FloorRule::UndergroundOnly,
        ..cfg_bands
    };
    let cfg_never = regia_phys_core::broadphase::BroadphaseConfig {
        floor_rule: FloorRule::Never,
        ..cfg_bands
    };
    let cfg_bounded = regia_phys_core::broadphase::BroadphaseConfig {
        world_bounds: Some([-64.0, -64.0, 64.0, 64.0]),
        ..cfg_bands
    };
    assert_ne!(cfg_bands.state_hash(), cfg_under.state_hash());
    assert_ne!(cfg_bands.state_hash(), cfg_never.state_hash());
    assert_ne!(cfg_under.state_hash(), cfg_never.state_hash());
    assert_ne!(cfg_bands.state_hash(), cfg_bounded.state_hash());

    // Every field `save` writes moves the hash, one field at a time, so a sim that folds its
    // bodies and its config cannot miss a changed body or setting.
    let body_hash = a.state_hash();
    let mut east = a;
    east.pos[0] += 1.0;
    let mut up = a;
    up.pos[1] += 1.0;
    let mut south = a;
    south.pos[2] += 1.0;
    let mut wider = a;
    wider.radius += 0.5;
    let mut lower = a;
    lower.band[0] -= 1.0;
    let mut taller = a;
    taller.band = [0.0, 3.0];
    let mut covered = a;
    covered.underground = true;
    for (field, body) in [
        ("pos[0]", east),
        ("pos[1]", up),
        ("pos[2]", south),
        ("radius", wider),
        ("band[0]", lower),
        ("band[1]", taller),
        ("underground", covered),
    ] {
        assert_ne!(body.state_hash(), body_hash, "the body hash skips {field}");
        assert_persistent_change(&a, &body, field);
    }

    // Each setting is changed from the default by itself.
    use regia_phys_core::broadphase::BroadphaseConfig as Config;
    let config_hash = cfg_bands.state_hash();
    let changed = [
        (
            "cell_size",
            Config {
                cell_size: cfg_bands.cell_size + 0.5,
                ..cfg_bands
            },
        ),
        (
            "margin",
            Config {
                margin: cfg_bands.margin + 0.25,
                ..cfg_bands
            },
        ),
        (
            "max_cells",
            Config {
                max_cells: cfg_bands.max_cells + 1,
                ..cfg_bands
            },
        ),
        (
            "large_radius",
            Config {
                large_radius: Some(cfg_bands.cell_size),
                ..cfg_bands
            },
        ),
    ];
    for (field, config) in &changed {
        assert_ne!(config.state_hash(), config_hash, "the config hash skips {field}");
        assert_persistent_change(&cfg_bands, config, field);
    }

    // Inside an option the value is folded too, not only that it is set.
    let set = [
        (
            "large_radius",
            Config {
                large_radius: Some(8.0),
                ..cfg_bands
            },
            Config {
                large_radius: Some(9.0),
                ..cfg_bands
            },
        ),
        (
            "world_bounds",
            Config {
                world_bounds: Some([-64.0, -64.0, 64.0, 64.0]),
                ..cfg_bands
            },
            Config {
                world_bounds: Some([-64.0, -64.0, 64.0, 63.0]),
                ..cfg_bands
            },
        ),
    ];
    for (field, left, right) in &set {
        assert_persistent_change(left, right, field);
        assert_ne!(
            left.state_hash(),
            right.state_hash(),
            "the config hash skips the value of {field}"
        );
    }

    for (field, config) in [
        ("floor_rule underground", cfg_under),
        ("floor_rule never", cfg_never),
        ("world_bounds tag", cfg_bounded),
    ] {
        assert_persistent_change(&cfg_bands, &config, field);
    }
    assert_persistent_change(&cfg_under, &cfg_never, "floor_rule variants");
    let bounds = [-64.0, -32.0, 64.0, 32.0];
    let bounded = Config {
        world_bounds: Some(bounds),
        ..cfg_bands
    };
    for (axis, _) in bounds.iter().enumerate() {
        let mut changed_bounds = bounds;
        changed_bounds[axis] += 1.0;
        let changed = Config {
            world_bounds: Some(changed_bounds),
            ..bounded
        };
        assert_persistent_change(&bounded, &changed, &format!("world_bounds[{axis}]"));
    }

    // `max_cells` is folded in full. The two counts share their low half and differ only above it,
    // so a hash that narrows the count to its low half gives them the same value.
    let cells = |max_cells: usize| {
        Config {
            max_cells,
            ..cfg_bands
        }
        .state_hash()
    };
    let top = 1_usize << (usize::BITS - 1);
    let above_low_half = 1_usize << (usize::BITS / 2);
    assert_persistent_change(
        &Config {
            max_cells: top,
            ..cfg_bands
        },
        &Config {
            max_cells: top | above_low_half,
            ..cfg_bands
        },
        "max_cells high bits",
    );
    assert_ne!(
        cells(top),
        cells(top | above_low_half),
        "the config hash narrows max_cells"
    );
}

// Distinct finite values must survive both codecs; a matching hash alone cannot detect a lost field.
fn assert_persistent_change<T>(left: &T, right: &T, field: &str)
where
    T: regia_phys_core::state::DetState + StateHash + PartialEq + std::fmt::Debug,
{
    assert_ne!(left.state_hash(), right.state_hash(), "hash skips {field}");
    let left_bytes = snapshot(left, 17).expect("snapshot left");
    let right_bytes = snapshot(right, 17).expect("snapshot right");
    assert_ne!(left_bytes, right_bytes, "snapshot skips {field}");
    for (expected, bytes) in [(left, left_bytes), (right, right_bytes)] {
        let (tick, restored): (u64, T) = restore(&bytes).expect("restore field variant");
        assert_eq!(tick, 17);
        assert_eq!(&restored, expected, "restore loses {field}");
    }
}

#[test]
fn broadphase_snapshots_preserve_raw_float_bits() {
    use regia_phys_core::broadphase::BroadphaseConfig;

    let body = BroadBody::new(
        [f32::from_bits(0xffc0_1234), -0.0, f32::INFINITY],
        f32::from_bits(0x7fc0_5678),
        [f32::NEG_INFINITY, f32::from_bits(1)],
    );
    let bytes = snapshot(&body, 23).expect("snapshot body bits");
    let (tick, restored): (u64, BroadBody) = restore(&bytes).expect("restore body bits");
    let body_bits =
        |b: &BroadBody| [b.pos[0], b.pos[1], b.pos[2], b.radius, b.band[0], b.band[1]].map(f32::to_bits);
    assert_eq!(tick, 23);
    assert_eq!(body_bits(&restored), body_bits(&body));
    assert_eq!(restored.state_hash(), body.state_hash());

    let config = BroadphaseConfig {
        cell_size: -0.0,
        margin: f32::from_bits(2),
        world_bounds: Some([
            f32::from_bits(0xffc0_9012),
            -0.0,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ]),
        large_radius: Some(f32::from_bits(0x7fc0_3456)),
        ..BroadphaseConfig::default()
    };
    let bytes = snapshot(&config, 24).expect("snapshot config bits");
    let (tick, restored): (u64, BroadphaseConfig) = restore(&bytes).expect("restore config bits");
    assert_eq!(tick, 24);
    assert_eq!(restored.cell_size.to_bits(), config.cell_size.to_bits());
    assert_eq!(restored.margin.to_bits(), config.margin.to_bits());
    assert_eq!(
        restored.world_bounds.map(|b| b.map(f32::to_bits)),
        config.world_bounds.map(|b| b.map(f32::to_bits))
    );
    assert_eq!(
        restored.large_radius.map(f32::to_bits),
        config.large_radius.map(f32::to_bits)
    );
    assert_eq!(restored.state_hash(), config.state_hash());
}
