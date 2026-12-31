// SPDX-License-Identifier: MPL-2.0

//! Unit and integration tests for [`regia_phys_core::query::free_spot`].

use regia_phys_core::collide::response::hooks::{BodyLayers, PairFilter};
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp, Scale};
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hash::StateHash;
use regia_phys_core::query::free_spot::{
    FloorBandParams, FreeSpotOccupant, FreeSpotRingParams, LayeredFreeSpotFloor, NoFloorConstraint,
    free_spot, free_spot_or_fallback, free_spot_oriented, local_offset_to_world, point_clear,
};
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::state::{restore, snapshot};

fn quad(y: f32, x0: f32, x1: f32, z0: f32, z1: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[x0, y, z0], [x1, y, z1], [x1, y, z0]],
        [[x0, y, z0], [x0, y, z1], [x1, y, z1]],
    ]
}

#[test]
fn free_spot_picks_first_open_offset_in_slice_order() {
    let center = [10.0, 2.0, -4.0];
    let offsets = [[-3.0, 0.0], [3.0, 0.0], [0.0, -3.0]];
    let radius = 0.4;
    let floor = NoFloorConstraint;

    let first = free_spot(center, &offsets, radius, &[], &floor);
    assert_eq!(first, Some([7.0, 2.0, -4.0]));

    // Block the first offset: the second offset must win.
    let blockers = [FreeSpotOccupant::new(1, [7.2, 2.0, -4.0], 0.5)];
    let second = free_spot(center, &offsets, radius, &blockers, &floor);
    assert_eq!(second, Some([13.0, 2.0, -4.0]));

    // Block all three offsets: returns None.
    let all_blocked = [
        FreeSpotOccupant::new(1, [7.0, 2.0, -4.0], 0.5),
        FreeSpotOccupant::new(2, [13.0, 2.0, -4.0], 0.5),
        FreeSpotOccupant::new(3, [10.0, 2.0, -7.0], 0.5),
    ];
    assert_eq!(free_spot(center, &offsets, radius, &all_blocked, &floor), None);
}

#[test]
fn free_spot_oriented_rotates_offsets_and_honors_exclude_id_and_pair_filter() {
    let center = [0.0, 1.0, 0.0];
    let yaw = core::f32::consts::FRAC_PI_2;
    let offsets = [[-4.0, 0.0], [4.0, 0.0]];
    let radius = 0.35;
    let floor = NoFloorConstraint;

    // With yaw = pi/2, local (-4, 0) maps to (0, 1, +4).
    let expected_first = local_offset_to_world(offsets[0], center, yaw);
    assert!(expected_first[0].abs() < 1e-5);
    assert!((expected_first[2] - 4.0).abs() < 1e-5);

    // An occupant at the first spot with id == exclude_id is ignored.
    let self_occ = [FreeSpotOccupant::new(42, expected_first, 1.0)];
    assert!(point_clear(
        expected_first,
        radius,
        &self_occ,
        Some(42),
        PairFilter::default(),
        BodyLayers::ALL,
        u64::MAX,
    ));
    assert!(!point_clear(
        expected_first,
        radius,
        &self_occ,
        Some(99),
        PairFilter::default(),
        BodyLayers::ALL,
        u64::MAX,
    ));

    // A PairFilter that separates layers or enforces spawn age lets the first spot stay clear.
    let mut layered_occ = FreeSpotOccupant::new(7, expected_first, 1.0);
    layered_occ.layers = BodyLayers {
        member: 0b10,
        collides: 0b10,
    };
    layered_occ.age_ticks = 2;
    let layer_filter = PairFilter {
        layer_mask: 0b01,
        min_age_ticks: 0,
    };
    let got = free_spot_oriented(
        center,
        yaw,
        &offsets,
        radius,
        &[layered_occ],
        None,
        layer_filter,
        BodyLayers {
            member: 0b01,
            collides: 0b01,
        },
        10,
        &floor,
    );
    assert_eq!(got, Some(expected_first));

    let age_filter = PairFilter {
        layer_mask: u32::MAX,
        min_age_ticks: 5,
    };
    let got_age = free_spot_oriented(
        center,
        yaw,
        &offsets,
        radius,
        &[FreeSpotOccupant {
            layers: BodyLayers::ALL,
            age_ticks: 2,
            ..layered_occ
        }],
        None,
        age_filter,
        BodyLayers::ALL,
        10,
        &floor,
    );
    assert_eq!(got_age, Some(expected_first));
}

#[test]
fn free_spot_layered_floor_keeps_exits_on_deck_and_falls_back_to_center() {
    let frame = GridFrame {
        origin: [-20.0, -20.0],
        spacing: 2.0,
        height_scale: Scale::IDENTITY,
        ..GridFrame::default()
    };
    let terrain =
        HeightGrid::new(frame, HeightInterp::Bilinear, 21, 21, vec![-10.0; 441]).expect("height grid");
    // A raised deck at y = 0 covering x in [-4, 12], z in [-6, 6].
    let deck = quad(0.0, -4.0, 12.0, -6.0, 6.0);
    let params = LayeredGroundParams::default();
    let surfaces = StaticTriSet::build(&deck, &[], &[], params).expect("deck tris");
    let ground = LayeredGround::new(&terrain, Some(&surfaces), params);
    let floor = LayeredFreeSpotFloor::new(&ground, FloorBandParams::REGIA);

    // Center near the left edge (-2, 0, 0): local (-4, 0) lands off the deck (-6, 0),
    // while (+4, 0) lands on the deck (+2, 0).
    let offsets = [[-4.0, 0.0], [4.0, 0.0]];
    let chosen = free_spot([-2.0, 0.0, 0.0], &offsets, 0.35, &[], &floor);
    assert_eq!(chosen, Some([2.0, 0.0, 0.0]));

    // When every offset lands off the deck, free_spot_or_fallback returns center (not the outdoor fallback).
    let off_deck = [[-10.0, 0.0], [0.0, 12.0]];
    let fallback_center = free_spot_or_fallback(
        [-2.0, 0.0, 0.0],
        0.0,
        &off_deck,
        [-18.0, 0.0],
        0.35,
        &[],
        None,
        PairFilter::default(),
        BodyLayers::ALL,
        u64::MAX,
        &floor,
    );
    assert_eq!(fallback_center, [-2.0, 0.0, 0.0]);

    // Outdoors (no floor anchor), all blocked returns the transformed fallback offset.
    let outdoor_fallback = free_spot_or_fallback(
        [1.0, 2.0, 3.0],
        0.0,
        &[],
        [-14.5, 0.0],
        0.35,
        &[],
        None,
        PairFilter::default(),
        BodyLayers::ALL,
        u64::MAX,
        &NoFloorConstraint,
    );
    assert_eq!(outdoor_fallback, [-13.5, 2.0, 3.0]);
}

#[test]
fn free_spot_params_defaults_differ_from_compat_fixture_and_round_trip() {
    let regia = FreeSpotRingParams::REGIA;
    let compat = FreeSpotRingParams::compat_fixture();
    assert_ne!(regia, compat);
    assert_ne!(FloorBandParams::REGIA, FloorBandParams::compat_fixture());

    let bytes = snapshot(&regia, 17).expect("snapshot ring params");
    let (tick, restored) = restore::<FreeSpotRingParams>(&bytes).expect("restore ring params");
    assert_eq!(tick, 17);
    assert_eq!(restored, regia);
    assert_eq!(regia.state_hash(), restored.state_hash());

    let occ = FreeSpotOccupant::new(9, [1.5, -2.25, 3.75], 2.5);
    let occ_bytes = snapshot(&occ, 3).expect("snapshot occupant");
    let (occ_tick, occ_restored) = restore::<FreeSpotOccupant>(&occ_bytes).expect("restore occupant");
    assert_eq!(occ_tick, 3);
    assert_eq!(occ_restored, occ);
    assert_eq!(occ.state_hash(), occ_restored.state_hash());
}
