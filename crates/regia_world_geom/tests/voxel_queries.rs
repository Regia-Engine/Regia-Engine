// SPDX-License-Identifier: MPL-2.0
//! The voxel field in the world geometry (spec 122 §§ 11.3 and 11.4): the simulation queries across and inside a
//! volume's domain, the voxel edit, the state hash, the snapshot and the handshake.
#![cfg(feature = "d2_voxels")]
#![allow(clippy::unwrap_used)]

pub mod voxel_map;

use std::fmt::Write as _;

use regia_voxel_core::{CsgMode, Material, Shape, VOXEL_BITS_VERSION, VoxelField};
use regia_world_geom::cook::CookOutput;
use regia_world_geom::voxel_source::VoxelVolumeSource;
use regia_world_geom::voxel_table::DomainRect;
use regia_world_geom::{
    Band, FaceMask, GeomHandshakeError, GeomLoadError, GeomSnapshotError, GeomState, GroundEdit, Push,
    SegmentHit, SpanBuf, SurfaceHit, SurfaceKind, VoxelDirty, VoxelOp, WorldGeom,
};
use voxel_map::{cook_doc, document, files};

/// The committed answers of [`query_table`].
const TABLE: &str = include_str!("fixtures/voxel_query_table.txt");

/// The map with one volume 20 m wide around the tube: the tube is a closed cavity of the field, its floor at -14 m and
/// its ceiling at -4 m, and the rolling ground above it is the field's surface.
struct Map {
    geom: WorldGeom,
    /// The same file loaded without its field: the ground lattice everywhere.
    bare: WorldGeom,
    domain: DomainRect,
    bytes: Vec<u8>,
    voxfield: Vec<u8>,
}

fn cooked_quarry(half_width_mm: i32) -> CookOutput {
    let mut doc = document();
    let half = half_width_mm;
    let mut volume = VoxelVolumeSource::new("quarry", [-half, -18_000, -half], [half, 6000, half]);
    volume.strata = vec![(1000, 1), (2000, 2), (1, 3)];
    volume.layer_material = 7;
    doc.voxel_volumes = vec![volume];
    cook_doc(&doc, &files(5.0)).unwrap_or_else(|e| panic!("{e} ({})", e.code()))
}

fn map() -> Map {
    let out = cooked_quarry(10_000);
    let bytes = out.file.encode().unwrap();
    let voxfield = out.voxfield.unwrap();
    Map {
        geom: WorldGeom::from_cooked_with_voxels(&bytes, &voxfield).unwrap(),
        bare: WorldGeom::from_cooked(&bytes).unwrap(),
        domain: out.report.voxels.volumes[0].domain,
        bytes,
        voxfield,
    }
}

fn plain_map() -> WorldGeom {
    let out = cook_doc(&document(), &files(6.0)).unwrap();
    WorldGeom::from_cooked(&out.file.encode().unwrap()).unwrap()
}

fn sphere(mode: CsgMode, center_mm: [i32; 3], radius_mm: i32) -> VoxelOp {
    VoxelOp {
        mode,
        shape: Shape::Sphere { center_mm, radius_mm },
    }
}

fn carve(geom: &WorldGeom, state: &mut GeomState, center_mm: [i32; 3], radius_mm: i32) -> VoxelDirty {
    let mut dirty = VoxelDirty::default();
    state
        .apply_voxel_op(geom, &sphere(CsgMode::Carve, center_mm, radius_mm), &mut dirty)
        .unwrap();
    dirty
}

fn near(a: f32, b: f32, tolerance: f32) -> bool {
    (a - b).abs() <= tolerance
}

fn m(mm: i64) -> f32 {
    mm as f32 / 1000.0
}

/// A state with a pit, a tunnel into the tube and a filled mound.
fn dug(geom: &WorldGeom) -> GeomState {
    let mut state = geom.new_state();
    carve(geom, &mut state, [5000, 0, 5000], 2000);
    carve(geom, &mut state, [0, -1000, 0], 2000);
    carve(geom, &mut state, [0, -3500, 0], 1500);
    let mut dirty = VoxelDirty::default();
    let mound = sphere(CsgMode::Fill(Material(9)), [-5000, 1500, -5000], 1500);
    state.apply_voxel_op(geom, &mound, &mut dirty).unwrap();
    state
}

#[test]
fn support_crosses_a_volume_ring_with_step_le_10mm() {
    let map = map();
    let (state, bare_state) = (map.geom.new_state(), map.bare.new_state());
    let DomainRect {
        min_mm: lo,
        max_mm: hi,
    } = map.domain;
    let (mut crossings, mut widest) = (0, 0.0_f32);
    let mut cross = |inside: [i64; 2], outside: [i64; 2]| {
        let at = |p: [i64; 2]| {
            let (x, z) = (m(p[0]), m(p[1]));
            let voxel = map.geom.support(&state, x, z, 4.0).floor;
            (voxel, map.bare.support(&bare_state, x, z, 4.0).floor.y)
        };
        let ((within, ground_within), (beyond, ground_beyond)) = (at(inside), at(outside));
        assert_eq!(within.kind, SurfaceKind::Voxel, "{inside:?}");
        assert_eq!(beyond.kind, SurfaceKind::Ground, "{outside:?}");
        assert_eq!(beyond.y.to_bits(), ground_beyond.to_bits(), "{outside:?}");
        // The step of the seam, without what the ground itself rises over the two millimeters between the points.
        let step = ((within.y - beyond.y) - (ground_within - ground_beyond)).abs();
        assert!(
            step <= 0.010,
            "a step of {step} m between {inside:?} and {outside:?}"
        );
        widest = regia_detsim::float::det_max(widest, step);
        crossings += 1;
    };
    for x in (lo[0]..hi[0]).step_by(97) {
        cross([x, lo[1]], [x, lo[1] - 1]);
        cross([x, hi[1] - 1], [x, hi[1]]);
    }
    for z in (lo[1]..hi[1]).step_by(97) {
        cross([lo[0], z], [lo[0] - 1, z]);
        cross([hi[0] - 1, z], [hi[0], z]);
    }
    assert!(crossings > 700, "{crossings}");
    println!("{crossings} crossings, widest step {widest} m");
}

#[test]
fn answers_outside_the_domain_are_the_ones_without_the_field() {
    let map = map();
    let (state, bare_state) = (dug(&map.geom), map.bare.new_state());
    let (mut spans, mut bare_spans) = (SpanBuf::default(), SpanBuf::default());
    let mut outside = 0;
    for k in 0..61 * 61 {
        let (x, z) = ((k % 61) as f32 * 0.5 - 15.0, (k / 61) as f32 * 0.5 - 15.0);
        if map.domain.contains((x * 1000.0) as i64, (z * 1000.0) as i64) {
            continue;
        }
        outside += 1;
        for y in [4.0, -5.5] {
            assert_eq!(
                map.geom.support(&state, x, z, y),
                map.bare.support(&bare_state, x, z, y)
            );
            assert_eq!(
                map.geom.surface_at(&state, x, z, y, 0.0),
                map.bare.surface_at(&bare_state, x, z, y, 0.0)
            );
        }
        map.geom.floors_at(&state, x, z, &mut spans);
        map.bare.floors_at(&bare_state, x, z, &mut bare_spans);
        assert_eq!(spans.spans(), bare_spans.spans());
        let (from, to) = ([x, 4.0, z], [x, -9.0, z]);
        assert_eq!(
            map.geom.segment(&state, from, to, FaceMask::SOLID),
            map.bare.segment(&bare_state, from, to, FaceMask::SOLID)
        );
    }
    assert!(outside > 1500, "{outside}");
}

#[test]
fn dig_through_a_tube_wall_opens_the_column() {
    let map = map();
    let geom = &map.geom;
    let mut state = geom.new_state();
    let ground = map.bare.support(&map.bare.new_state(), 0.0, 0.0, 3.0).floor.y;

    let above = geom.support(&state, 0.0, 0.0, 3.0);
    assert_eq!(above.floor.kind, SurfaceKind::Voxel);
    assert!(
        near(above.floor.y, ground, 0.01),
        "{above:?} over ground {ground}"
    );
    assert!(above.ceiling.is_none());
    let inside = geom.support(&state, 0.0, 0.0, -5.5);
    assert!(near(inside.floor.y, -14.0, 0.02), "{inside:?}");
    assert!(near(inside.ceiling.unwrap().y, -4.0, 0.02), "{inside:?}");
    assert!(geom.covered_at(&state, 0.0, 0.0, -5.5));

    carve(geom, &mut state, [0, -1000, 0], 2000);
    carve(geom, &mut state, [0, -3500, 0], 1500);

    let opened = geom.support(&state, 0.0, 0.0, 3.0);
    assert_eq!(opened.floor.kind, SurfaceKind::Voxel);
    assert!(near(opened.floor.y, -14.0, 0.02), "{opened:?}");
    assert!(opened.ceiling.is_none(), "{opened:?}");
    assert!(!geom.covered_at(&state, 0.0, 0.0, -5.5));
    let drop = geom
        .segment(&state, [0.0, 3.0, 0.0], [0.0, -16.0, 0.0], FaceMask::SOLID)
        .unwrap();
    assert_eq!(drop.kind, SurfaceKind::Voxel);
    assert!(near(drop.point[1], -14.0, 0.05), "{drop:?}");
}

#[test]
fn carve_overhang_has_a_roof() {
    let map = map();
    let geom = &map.geom;
    let mut state = geom.new_state();
    let ground = geom.support(&state, 6.0, 6.0, 3.0).floor.y;
    carve(geom, &mut state, [6000, -3000, 6000], 1500);

    let cave = geom.support(&state, 6.0, 6.0, -3.0);
    assert_eq!(cave.floor.kind, SurfaceKind::Voxel);
    assert!(near(cave.floor.y, -4.5, 0.1), "{cave:?}");
    assert!(cave.floor.normal[1] > 0.9, "{cave:?}");
    let roof = cave.ceiling.unwrap();
    assert_eq!(roof.kind, SurfaceKind::Voxel);
    assert!(near(roof.y, -1.5, 0.1), "{cave:?}");
    // A roof's normal faces up, as the one of a mesh roof (spec 121 § 5.2).
    assert!(roof.normal[1] > 0.9, "{cave:?}");
    let plain = plain_map();
    let mesh_roof = plain.support(&plain.new_state(), 0.0, 0.0, -5.5).ceiling.unwrap();
    assert!(
        mesh_roof.tri.is_some() && mesh_roof.normal[1] > 0.9,
        "{mesh_roof:?}"
    );
    let lid = geom.ceiling_above(&state, 6.0, 6.0, cave.floor.y).unwrap();
    assert_eq!(lid.y.to_bits(), roof.y.to_bits());

    // The untouched ground above is a second floor on the same column.
    let mut spans = SpanBuf::default();
    geom.floors_at(&state, 6.0, 6.0, &mut spans);
    let floors: Vec<f32> = spans.spans().iter().map(|s| s.floor.y).collect();
    assert_eq!(floors.len(), 2, "{floors:?}");
    assert!(
        floors.contains(&cave.floor.y) && floors.contains(&ground),
        "{floors:?}"
    );
    assert_eq!(geom.place_floor(&state, 6.0, 6.0).y.to_bits(), ground.to_bits());
}

#[test]
fn projectile_hits_dug_rock_not_air() {
    let map = map();
    let geom = &map.geom;
    let mut state = geom.new_state();
    let shoot = |state: &GeomState, from: [f32; 3], to: [f32; 3]| -> Option<SegmentHit> {
        geom.segment(state, from, to, FaceMask::SOLID)
    };
    let (above, below) = ([5.0, 4.0, 5.0], [5.0, -9.0, 5.0]);
    let before = shoot(&state, above, below).unwrap();
    let ground = geom.support(&state, 5.0, 5.0, 4.0).floor.y;
    assert!(near(before.point[1], ground, 0.05), "{before:?} over {ground}");

    carve(geom, &mut state, [5000, 0, 5000], 2000);

    // Down: the bottom of the pit, not the ground that was there.
    let bottom = shoot(&state, above, below).unwrap();
    assert_eq!(bottom.kind, SurfaceKind::Voxel);
    assert!(near(bottom.point[1], -2.0, 0.1), "{bottom:?}");
    // Through the dug rock: air now.
    let (left, right) = ([4.0, -0.8, 5.0], [6.0, -0.8, 5.0]);
    assert!(
        shoot(&geom.new_state(), left, right).is_some(),
        "solid before the dig"
    );
    assert_eq!(shoot(&state, left, right), None);
    assert!(geom.line_of_sight(&state, left, right));
    // Along: the pit's wall.
    let wall = shoot(&state, [5.0, -1.0, 5.0], [8.5, -1.0, 5.0]).unwrap();
    assert_eq!(wall.kind, SurfaceKind::Voxel);
    assert!(
        near(wall.point[0], 5.0 + regia_detsim::math::sqrt(3.0), 0.1),
        "{wall:?}"
    );
    assert!(wall.tri.is_none());
    // A mask without voxels passes through the field.
    assert_eq!(geom.segment(&state, above, below, FaceMask::WALL), None);
}

#[test]
fn a_disc_is_pushed_out_of_a_dug_wall() {
    let map = map();
    let geom = &map.geom;
    let mut state = geom.new_state();
    carve(geom, &mut state, [5000, 0, 5000], 2000);
    let band = Band { lo: -1.2, hi: -0.8 };
    // Half a meter of the disc is in the wall at 6.73 m.
    let pushed = geom.push_disc(&state, 6.6, 5.0, 0.5, band);
    assert!(pushed.contacts > 0, "{pushed:?}");
    assert!(pushed.xz[0] < 6.4, "{pushed:?}");
    let settled = geom.push_disc(&state, 5.0, 5.0, 0.5, band);
    assert_eq!(
        settled,
        Push {
            xz: [5.0, 5.0],
            contacts: 0,
            last: None
        }
    );
}

#[test]
fn voxel_op_reports_what_changed() {
    let map = map();
    let geom = &map.geom;
    let mut state = geom.new_state();
    let fresh = state.clone();
    let before = (state.generation(), state.state_hash());
    let hash = map.geom.voxels().unwrap().field_hash();

    let dirty = carve(geom, &mut state, [5000, 0, 5000], 2000);
    assert!(!dirty.bricks.is_empty());
    assert!(dirty.bricks.windows(2).all(|w| w[0].volume == w[1].volume));
    let [lo, hi] = dirty.bounds_mm;
    for a in [0, 2] {
        assert!(lo[a] <= 3000 && 7000 <= hi[a], "{dirty:?}");
        assert!(-2000 <= lo[a] && hi[a] <= 12_000, "{dirty:?}");
    }
    assert_eq!(state.generation().0, before.0.0 + 1, "one generation for one op");
    assert_ne!(state.state_hash(), before.1);

    // The loaded field and the clone taken before keep their voxels.
    assert_eq!(geom.voxels().unwrap().field_hash(), hash);
    assert_eq!(fresh.voxels().unwrap().field_hash(), hash);
    assert_ne!(state.voxels().unwrap().field_hash(), hash);
    assert_eq!(fresh.state_hash(), geom.new_state().state_hash());

    // The same carve again finds only air, and an op off the volume finds nothing.
    for center in [[5000, 0, 5000], [25_000, 0, 25_000]] {
        let (generation, hash) = (state.generation(), state.state_hash());
        let again = carve(geom, &mut state, center, 1000);
        assert!(again.bricks.is_empty(), "{again:?}");
        assert_eq!(again.bounds_mm, [[0; 3]; 2]);
        assert_eq!((state.generation(), state.state_hash()), (generation, hash));
    }

    // A refused op changes nothing and leaves an empty report.
    let mut report = dirty;
    let kept = state.clone();
    let error = state
        .apply_voxel_op(geom, &sphere(CsgMode::Carve, [0; 3], 0), &mut report)
        .unwrap_err();
    assert_eq!(error.code(), "voxel_op_bad_shape");
    let air = sphere(CsgMode::Fill(Material::AIR), [0; 3], 500);
    let error = state.apply_voxel_op(geom, &air, &mut report).unwrap_err();
    assert_eq!(error.code(), "voxel_op_bad_material");
    assert_eq!(report, VoxelDirty::default());
    assert_eq!(state, kept);
}

#[test]
fn a_map_without_volumes_has_no_field_to_edit() {
    let geom = plain_map();
    let mut state = geom.new_state();
    let before = state.clone();
    assert!(geom.voxels().is_none() && state.voxels().is_none());
    let dirty = carve(&geom, &mut state, [0, 0, 0], 2000);
    assert_eq!(dirty, VoxelDirty::default());
    assert_eq!(state, before);
}

/// The answers a restored state must repeat.
fn answers(geom: &WorldGeom, state: &GeomState) -> String {
    let mut out = String::new();
    query_table(geom, state, &mut out);
    out
}

#[test]
fn snapshot_restore_keeps_voxels_and_state_hash() {
    let map = map();
    let geom = &map.geom;
    let mut state = dug(geom);
    let crater = GroundEdit::Crater {
        x_mm: 20_000,
        z_mm: 20_000,
        radius_mm: 1500,
        depth_mm: 300,
    };
    state.apply_ground_edit(geom, &crater).unwrap();
    let mut bytes = Vec::new();
    state.encode(&mut bytes);
    assert_eq!(bytes[..4], 2u32.to_le_bytes());

    let restored = GeomState::decode(geom, &bytes).unwrap();
    assert_eq!(restored, state);
    assert_eq!(restored.state_hash(), state.state_hash());
    assert_eq!(restored.generation(), state.generation());
    assert_eq!(
        restored.voxels().unwrap().field_hash(),
        state.voxels().unwrap().field_hash()
    );
    assert_eq!(answers(geom, &restored), answers(geom, &state));
    let mut again = Vec::new();
    restored.encode(&mut again);
    assert_eq!(again, bytes);

    // A later edit has the same result on both.
    let (mut a, mut b) = (state.clone(), restored);
    carve(geom, &mut a, [3000, -2000, -3000], 1800);
    carve(geom, &mut b, [3000, -2000, -3000], 1800);
    assert_eq!(a.state_hash(), b.state_hash());
    assert_eq!(a, b);

    // An untouched field stores no brick.
    let mut fresh = Vec::new();
    geom.new_state().encode(&mut fresh);
    assert!(fresh.len() < 100, "{}", fresh.len());
    assert_eq!(GeomState::decode(geom, &fresh).unwrap(), geom.new_state());
}

#[test]
fn a_damaged_voxel_snapshot_is_refused() {
    let map = map();
    let geom = &map.geom;
    let mut bytes = Vec::new();
    dug(geom).encode(&mut bytes);
    for cut in (0..bytes.len()).step_by(211).chain([bytes.len() - 1]) {
        assert!(GeomState::decode(geom, &bytes[..cut]).is_err(), "cut at {cut}");
    }
    for at in (0..bytes.len()).step_by(173) {
        let mut bad = bytes.clone();
        bad[at] ^= 0x11;
        assert!(GeomState::decode(geom, &bad).is_err(), "byte {at}");
    }
    let mut long = bytes.clone();
    long.push(0);
    assert_eq!(GeomState::decode(geom, &long), Err(GeomSnapshotError::Corrupt));
    // Version 1 has no voxel section, so a map with volumes never wrote it.
    let mut old = bytes.clone();
    old[..4].copy_from_slice(&1u32.to_le_bytes());
    assert_eq!(GeomState::decode(geom, &old), Err(GeomSnapshotError::Corrupt));
    let mut newer = bytes;
    newer[..4].copy_from_slice(&3u32.to_le_bytes());
    assert_eq!(
        GeomState::decode(geom, &newer),
        Err(GeomSnapshotError::NewerVersion {
            found: 3,
            supported: 2
        })
    );
}

#[test]
fn snapshot_v1_still_decodes() {
    let geom = plain_map();
    // Version 1 by hand: version, map, generation 0, no blockers, no tiles, no heights, the hash of a fresh state.
    let mut bytes = 1u32.to_le_bytes().to_vec();
    bytes.extend_from_slice(&geom.content_hash());
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&regia_world_geom::edit::FRESH_STATE_HASH.to_le_bytes());
    let state = GeomState::decode(&geom, &bytes).unwrap();
    assert_eq!(state, geom.new_state());
    let mut again = Vec::new();
    state.encode(&mut again);
    assert_eq!(again, bytes, "a map without volumes still writes version 1");

    let mut edited = geom.new_state();
    let crater = GroundEdit::Crater {
        x_mm: 12_000,
        z_mm: -9000,
        radius_mm: 2000,
        depth_mm: 400,
    };
    edited.apply_ground_edit(&geom, &crater).unwrap();
    let mut bytes = Vec::new();
    edited.encode(&mut bytes);
    assert_eq!(bytes[..4], 1u32.to_le_bytes());
    assert_eq!(GeomState::decode(&geom, &bytes).unwrap(), edited);
}

#[test]
fn d1_edit_in_a_volume_is_refused() {
    let map = map();
    let geom = &map.geom;
    let mut state = geom.new_state();
    let crater = |x_mm: i32, z_mm: i32| GroundEdit::Crater {
        x_mm,
        z_mm,
        radius_mm: 2000,
        depth_mm: 500,
    };
    let before = state.clone();
    let berm = GroundEdit::Berm {
        x_mm: 0,
        z_mm: 0,
        radius_mm: 1500,
        height_mm: 200,
    };
    // In the middle, and from outside with its radius over the edge of the box.
    for edit in [crater(0, 0), crater(11_000, 0), crater(0, -11_000), berm] {
        let error = state.apply_ground_edit(geom, &edit).unwrap_err();
        assert_eq!(error.code(), "edit_in_voxel_volume", "{edit:?}");
        assert_eq!(state, before);
    }
    // A map loaded without its field keeps the rule: its cooked ground is still the seam's.
    let error = map
        .bare
        .new_state()
        .apply_ground_edit(&map.bare, &crater(0, 0))
        .unwrap_err();
    assert_eq!(error.code(), "edit_in_voxel_volume");
    let outside = state.apply_ground_edit(geom, &crater(20_000, 0));
    assert!(outside.is_ok(), "{outside:?}");
    assert_ne!(state.state_hash(), before.state_hash());
}

#[test]
fn voxel_bits_version_mismatch_is_refused() {
    let map = map();
    let ours = map.geom.handshake();
    assert_eq!(ours.voxel_bits, VOXEL_BITS_VERSION);
    assert_eq!(ours.content_hash, map.geom.content_hash());
    assert_eq!(ours.check(&map.geom.handshake()), Ok(()));
    let mut theirs = ours;
    theirs.voxel_bits += 1;
    let error = ours.check(&theirs).unwrap_err();
    assert_eq!(
        error,
        GeomHandshakeError::VoxelBits {
            ours: VOXEL_BITS_VERSION,
            theirs: VOXEL_BITS_VERSION + 1
        }
    );
    assert_eq!(error.code(), "geom_handshake_voxel_bits");
    // A peer that loaded the map without its field answers with other ground.
    let without = map.bare.handshake();
    assert_eq!(without.voxel_bits, 0);
    assert_eq!(
        ours.check(&without).unwrap_err().code(),
        "geom_handshake_voxel_bits"
    );
    let mut theirs = ours;
    theirs.query_bits += 1;
    assert_eq!(
        ours.check(&theirs).unwrap_err().code(),
        "geom_handshake_query_bits"
    );
    let mut theirs = ours;
    theirs.math_bits += 1;
    assert_eq!(
        ours.check(&theirs).unwrap_err().code(),
        "geom_handshake_math_bits"
    );
    assert_eq!(
        ours.check(&plain_map().handshake()).unwrap_err().code(),
        "geom_handshake_other_map"
    );
}

#[test]
fn a_field_of_another_map_is_refused() {
    let map = map();
    let refused =
        |geom: &[u8], voxfield: &[u8]| WorldGeom::from_cooked_with_voxels(geom, voxfield).unwrap_err();

    // The same volumes with one ball carved: a sound file with another hash.
    let mut field = VoxelField::decode(&map.voxfield).unwrap();
    let op = sphere(CsgMode::Carve, [5000, 0, 5000], 1000);
    field
        .apply(&op, &mut regia_voxel_core::OpReport::default())
        .unwrap();
    let mut carved = Vec::new();
    field.encode(&mut carved);
    let error = refused(&map.bytes, &carved);
    assert!(matches!(error, GeomLoadError::VoxelsMismatch), "{error}");
    assert_eq!(error.code(), "geom_voxels_mismatch");

    let other = cooked_quarry(9000);
    let error = refused(&map.bytes, &other.voxfield.unwrap());
    assert_eq!(error.code(), "geom_voxels_mismatch");

    let plain = cook_doc(&document(), &files(6.0)).unwrap();
    let error = refused(&plain.file.encode().unwrap(), &map.voxfield);
    assert_eq!(error.code(), "geom_voxels_mismatch");

    // A sound body under another hash: the header's `body_hash` starts at byte 28.
    let mut flipped = map.voxfield.clone();
    flipped[28] ^= 1;
    assert_eq!(refused(&map.bytes, &flipped).code(), "geom_voxels_mismatch");
    // The last voxel is air, which has no material: a body the format does not allow.
    let mut damaged = map.voxfield.clone();
    *damaged.last_mut().unwrap() ^= 1;
    assert_eq!(refused(&map.bytes, &damaged).code(), "geom_corrupt");
    assert!(WorldGeom::from_cooked_with_voxels(&map.bytes, &map.voxfield[..40]).is_err());
}

fn bits(v: f32) -> String {
    format!("{:08x}", v.to_bits())
}

fn write_hit(out: &mut String, hit: Option<SurfaceHit>) {
    match hit {
        None => out.push_str(" -"),
        Some(h) => {
            let [a, b, c] = h.normal.map(bits);
            write!(out, " {:?},{},{a},{b},{c},{}", h.kind, bits(h.y), h.material).unwrap();
        }
    }
}

/// Every answer as text, floats as their bits: 13 x 13 columns across the domain's edges at three heights, then rays
/// and disc pushes from the same small generator.
fn query_table(geom: &WorldGeom, state: &GeomState, out: &mut String) {
    for k in 0..13 * 13 {
        let (x, z) = ((k % 13) as f32 * 1.625 - 9.75, (k / 13) as f32 * 1.625 - 9.75);
        for y in [4.0, -3.0, -5.5] {
            let s = geom.support(state, x, z, y);
            write!(out, "support {} {} {}:", bits(x), bits(z), bits(y)).unwrap();
            write_hit(out, Some(s.floor));
            write_hit(out, s.ceiling);
            out.push('\n');
            let near = geom.surface_at(state, x, z, y, 0.25);
            write!(out, "surface_at {} {} {}:", bits(x), bits(z), bits(y)).unwrap();
            write_hit(out, near.under);
            write_hit(out, near.over);
            out.push('\n');
        }
    }
    let mut seed = 0x9e37_79b9_u32;
    // A step of 1/64 m on a range `lo..lo + span`: exact in f32 on every target.
    let mut draw = |lo: f32, span: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        lo + (seed % (span * 64)) as f32 / 64.0
    };
    for _ in 0..96 {
        let mut point = || [draw(-12.0, 24), draw(-9.0, 13), draw(-12.0, 24)];
        let (from, to) = (point(), point());
        write!(out, "segment {:?} {:?}:", from.map(bits), to.map(bits)).unwrap();
        match geom.segment(state, from, to, FaceMask::SOLID) {
            None => out.push_str(" -"),
            Some(h) => write!(out, " {:?},{},{:?}", h.kind, bits(h.t), h.point.map(bits)).unwrap(),
        }
        out.push('\n');
    }
    for _ in 0..96 {
        let (x, z, lo) = (draw(-10.0, 20), draw(-10.0, 20), draw(-7.0, 7));
        let push = geom.push_disc(state, x, z, 0.5, Band { lo, hi: lo + 1.5 });
        writeln!(
            out,
            "push {} {} {}: {:?} {}",
            bits(x),
            bits(z),
            bits(lo),
            push.xz.map(bits),
            push.contacts
        )
        .unwrap();
    }
}

fn whole_table() -> String {
    let map = map();
    let mut out = String::from("fresh\n");
    query_table(&map.geom, &map.geom.new_state(), &mut out);
    out.push_str("dug\n");
    let state = dug(&map.geom);
    query_table(&map.geom, &state, &mut out);
    writeln!(out, "state_hash {:016x}", state.state_hash()).unwrap();
    out
}

/// The same bits on every processor: the table was written once and every runner compares it.
#[test]
fn voxel_query_table() {
    let got = whole_table();
    let mut lines = 0;
    for (k, (a, b)) in got.lines().zip(TABLE.lines()).enumerate() {
        assert_eq!(a, b, "line {}", k + 1);
        lines += 1;
    }
    assert_eq!(lines, got.lines().count());
    assert_eq!(lines, TABLE.lines().count());
    for kind in ["segment", "push", "Voxel", "Ground"] {
        assert!(TABLE.contains(kind), "{kind}");
    }
}

/// Writes the fixture [`voxel_query_table`] compares. Only for an intended change of the answers, with a new
/// `QUERY_BITS_VERSION` or `VOXEL_BITS_VERSION`.
#[test]
#[ignore = "writes tests/fixtures/voxel_query_table.txt"]
fn write_the_voxel_query_table() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/voxel_query_table.txt"
    );
    std::fs::write(path, whole_table()).unwrap();
}
