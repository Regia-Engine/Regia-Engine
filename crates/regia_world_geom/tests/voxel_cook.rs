// SPDX-License-Identifier: MPL-2.0
//! The voxel volumes of the mesh-layer cook (spec 122 §§ 11.1, 11.2 and 11.5): the field against the ground it was
//! made from, the bytes, the table, and one failing map for each check.
#![cfg(feature = "d2_voxels")]
#![allow(clippy::unwrap_used)]

pub mod voxel_map;

use std::collections::BTreeMap;

use regia_voxel_core::{CsgMode, DIST_ONE, Material, Op, OpLog, Shape, Voxel, VoxelCoord, VoxelField};
use regia_world_geom::checks::CheckFinding;
use regia_world_geom::cook::{CookError, CookOutput, cook_with_voxel_cap};
use regia_world_geom::cooked::CookedMeshLayers;
use regia_world_geom::meshlayers::{BlockerSource, MESH_LAYERS_FORMAT_VERSION, MeshLayersDocument};
use regia_world_geom::voxel_source::VoxelVolumeSource;
use regia_world_geom::voxel_table::volume_cuts;
use voxel_map::{SAMPLES, cook_doc, cook_with, document, files, ground_sample_m, hex};

/// The hash of the cooked file and of `<map>.voxfield` of [`quarry`], the same on every architecture.
const COOKED: &str = "39bebd903e10c2eb2979f9d916771c6f08ca571b6f645e01d5faba949c7a1fbc";
const VOXFIELD: &str = "5682222ba0b549df0a40a7142e27e46825f191bf601528c0ecfa09d830161fcf";

const CHECKS: [&str; 7] = [
    "voxel_volume_too_large",
    "voxel_volumes_touch",
    "voxel_ground_outside_box",
    "layer_crosses_voxel_volume",
    "blocker_in_voxel_volume",
    "voxel_ring_step",
    "voxel_over_budget",
];

const TUBE: u8 = 7;

/// A box 20 m wide around the tube, from 18 m under the ground to 6 m over it.
fn quarry_source() -> VoxelVolumeSource {
    let mut volume = VoxelVolumeSource::new("quarry", [-10_000, -18_000, -10_000], [10_000, 6000, 10_000]);
    volume.strata = vec![(1000, 1), (2000, 2), (1, 3)];
    volume.layer_material = TUBE;
    volume
}

fn quarry() -> MeshLayersDocument {
    let mut doc = document();
    doc.voxel_volumes = vec![quarry_source()];
    doc
}

fn sphere(mode: CsgMode, center_mm: [i32; 3], radius_mm: i32) -> Op {
    Op {
        mode,
        shape: Shape::Sphere { center_mm, radius_mm },
    }
}

/// The files of the map plus the volume's authored ops.
fn files_with_ops(ops: &[Op]) -> BTreeMap<String, Vec<u8>> {
    let mut log = OpLog::new();
    for op in ops {
        log.push(*op);
    }
    let mut bytes = Vec::new();
    log.encode(&mut bytes);
    let mut out = files(5.0);
    out.insert("quarry.oplog".into(), bytes);
    out
}

fn cooked(doc: &MeshLayersDocument, files: &BTreeMap<String, Vec<u8>>) -> CookOutput {
    cook_doc(doc, files).unwrap_or_else(|e| match e {
        CookError::Checks(report) => panic!("{report}"),
        e => panic!("{e} ({})", e.code()),
    })
}

fn field_of(out: &CookOutput) -> VoxelField {
    VoxelField::decode(out.voxfield.as_deref().unwrap()).unwrap()
}

/// The finding `code` of a cook that must fail on it.
fn refused(result: Result<CookOutput, CookError>, code: &str) -> CheckFinding {
    match result {
        Ok(_) => panic!("the cook passed, {code} was due"),
        Err(CookError::Checks(report)) => {
            assert!(!report.passed);
            assert_eq!(report.failure_code(), code, "{report}");
            report
                .checks
                .iter()
                .find(|c| c.code == code && !c.passed)
                .cloned()
                .unwrap_or_else(|| panic!("no {code} in {report}"))
        }
        Err(e) => panic!("{e} ({}), {code} was due", e.code()),
    }
}

/// The voxel of lattice point `[x, y, z]` of the first volume.
fn voxel(field: &VoxelField, at: [i64; 3]) -> Voxel {
    let [x, y, z] = at.map(|c| u16::try_from(c).unwrap());
    let volume = field.volumes()[0].id;
    field.voxel(VoxelCoord { volume, x, y, z }).unwrap()
}

/// The lattice point nearest under a world point, millimeters.
fn point_at(field: &VoxelField, mm: [i64; 3]) -> [i64; 3] {
    let spec = field.volumes()[0];
    [0, 1, 2].map(|a| (mm[a] - i64::from(spec.origin_mm[a])).div_euclid(i64::from(spec.voxel_mm)))
}

#[test]
fn cook_twice_gives_identical_bytes() {
    let mut doc = quarry();
    // The input hash in the cooked header covers the text of both source files. The pinned bytes are those of files
    // written at format version 2, so they also show that such files still cook to the same bytes.
    doc.version = 2;
    doc.voxel_volumes[0].ops = Some("quarry.oplog".into());
    let mut files = files_with_ops(&[
        sphere(CsgMode::Carve, [4000, 0, 4000], 1500),
        sphere(CsgMode::Fill(Material(9)), [-5000, 1000, -5000], 1200),
    ]);
    let passages = String::from_utf8(files["p.ron"].clone()).unwrap();
    let step = format!("(\n    version: {MESH_LAYERS_FORMAT_VERSION},");
    assert!(passages.starts_with(&step), "{passages}");
    let passages = passages.replacen(&step, "(\n    version: 2,", 1);
    files.insert("p.ron".into(), passages.into_bytes());
    let (a, b) = (cooked(&doc, &files), cooked(&doc, &files));
    let bytes = a.file.encode().unwrap();
    assert_eq!(bytes, b.file.encode().unwrap());
    assert_eq!(a.voxfield, b.voxfield);
    assert_eq!(a.report, b.report);

    let field = field_of(&a);
    let mut again = Vec::new();
    field.encode(&mut again);
    assert_eq!(Some(again), a.voxfield, "the file is the field's canonical form");
    assert_eq!(voxel(&field, point_at(&field, [4000, 0, 4000])), Voxel::AIR);
    assert_eq!(
        voxel(&field, point_at(&field, [-5000, 1000, -5000])).material,
        Material(9)
    );

    let (file, voxfield) = (
        hex(&blake3::hash(&bytes)),
        hex(&blake3::hash(a.voxfield.as_deref().unwrap())),
    );
    println!("cooked {file}\nvoxfield {voxfield}");
    assert_eq!(file, COOKED);
    assert_eq!(voxfield, VOXFIELD);
}

#[test]
fn voxelized_ground_matches_the_lattice() {
    let out = cooked(&quarry(), &files(5.0));
    let row = &out.report.voxels.volumes[0];
    assert!(row.ring_step_um <= 10_000, "{} um at the ring", row.ring_step_um);

    // The ground samples are lattice points of the volume: there the field's surface is read off one column.
    let field = field_of(&out);
    let spec = field.volumes()[0];
    let mm = i64::from(spec.voxel_mm);
    let (mut columns, mut worst) = (0, 0.0f64);
    for j in 0..SAMPLES {
        for i in 0..SAMPLES {
            let world = [i, j].map(|k| (i64::from(k) - 64) * 500);
            let inside = (0..2).all(|a| row.domain.min_mm[a] <= world[a] && world[a] < row.domain.max_mm[a]);
            if !inside {
                continue;
            }
            assert_eq!((world[0] - i64::from(spec.origin_mm[0])).rem_euclid(mm), 0);
            assert_eq!((world[1] - i64::from(spec.origin_mm[2])).rem_euclid(mm), 0);
            let ground_mm = ground_sample_m(i, j) * 1000.0;
            let [x, _, z] = point_at(&field, [world[0], 0, world[1]]);
            // The surface is the highest change from solid to air.
            let top = i64::from(spec.points()[1]) - 1;
            let y = (0..top)
                .rev()
                .find(|&y| voxel(&field, [x, y, z]).dist < 0)
                .unwrap();
            let (below, above) = (voxel(&field, [x, y, z]), voxel(&field, [x, y + 1, z]));
            let share = f64::from(below.dist) / f64::from(i32::from(below.dist) - i32::from(above.dist));
            let floor = i64::from(spec.origin_mm[1]) as f64 + (y as f64 + share) * mm as f64;
            let step = (floor - ground_mm).abs();
            if step > worst {
                worst = step;
            }
            assert_eq!(below.material, Material(1), "the top stratum");
            columns += 1;
        }
    }
    println!(
        "{columns} columns, worst {worst:.3} mm, ring {} um",
        row.ring_step_um
    );
    assert!(columns > 1000);
    assert!(worst <= 10.0, "{worst:.3} mm between the field and the ground");
}

#[test]
fn strata_and_layers_give_the_materials_and_the_tube_stays_open() {
    let out = cooked(&quarry(), &files(5.0));
    let field = field_of(&out);
    let at = |mm: [i64; 3]| voxel(&field, point_at(&field, mm));
    // Beside the tube, away from its walls: by depth under a ground between -1.5 m and 1.5 m.
    assert_eq!(at([7000, 3000, 0]), Voxel::AIR);
    assert_eq!(at([7000, -8000, 0]).material, Material(3));
    // Inside the tube, 1.5 m over its floor, and in the wall under it.
    assert_eq!(at([0, -12_500, 0]).material, Material(0));
    assert!(i32::from(at([0, -12_500, 0]).dist) > DIST_ONE);
    assert_eq!(at([0, -14_500, 0]).material, Material(TUBE));
    // A solid point is negative and has a material; an air point has neither.
    for (_, counts) in field.brick_counts() {
        assert!(counts.air > 0 && counts.solid > 0 && counts.dense > 0);
    }
}

#[test]
fn the_cooked_file_holds_the_table_and_not_the_moved_triangles() {
    let out = cooked(&quarry(), &files(5.0));
    let bytes = out.file.encode().unwrap();
    let read = CookedMeshLayers::decode(&bytes).unwrap();
    assert_eq!(read.canonical, out.file.canonical);
    let table = &read.canonical.voxels;
    assert_eq!(table.len(), 1);
    assert_eq!(table[0].hole, "quarry");
    assert_eq!(table[0].field_hash, field_of(&out).field_hash());
    assert_eq!(table[0].spec, field_of(&out).volumes()[0]);
    // The whole tube lies in the volume: it is in the field, not in the canonical set.
    let row = &out.report.voxels.volumes[0];
    assert!(row.moved_triangles > 0);
    assert_eq!(read.canonical.triangles_sorted().len(), 0);
    let cuts = volume_cuts(&read.canonical).unwrap();
    assert_eq!(cuts.len(), 1);
    assert_eq!(cuts[0].rings, row.rings);
    assert_eq!(cuts[0].cut.len(), row.cut_triangles as usize);
    for code in CHECKS {
        let found = out.bake_report.checks.iter().find(|c| c.code == code);
        assert!(found.is_some_and(|c| c.passed), "{code} is reported and passes");
    }
    assert!(out.bake_report.passed);
}

#[test]
fn a_map_without_volumes_has_no_voxel_output() {
    let plain = cooked(&document(), &files(5.0));
    assert_eq!(plain.voxfield, None);
    assert!(plain.file.canonical.voxels.is_empty());
    assert!(plain.report.voxels.volumes.is_empty());
    assert!(
        plain.bake_report.checks.iter().all(|c| !CHECKS.contains(&c.code)),
        "the checks of volumes run on maps with volumes"
    );
    // An empty list is no list: the document writes as it did.
    let ron = document().to_ron().unwrap();
    assert!(!ron.contains("voxel"), "{ron}");
}

#[test]
fn touching_volumes_fail_voxel_volumes_touch() {
    let mut doc = quarry();
    let mut second = quarry_source();
    second.id = "pit".into();
    second.min_mm[0] = 10_000;
    second.max_mm[0] = 20_000;
    doc.voxel_volumes.push(second);
    let found = refused(cook_doc(&doc, &files(5.0)), "voxel_volumes_touch");
    assert!(
        found.location.contains("quarry") && found.location.contains("pit"),
        "{}",
        found.location
    );
}

#[test]
fn a_volume_of_too_many_bricks_fails_voxel_volume_too_large() {
    let mut doc = quarry();
    doc.voxel_volumes[0].voxel_mm = 125;
    doc.voxel_volumes[0].min_mm[2] = -70_000;
    doc.voxel_volumes[0].max_mm[2] = 70_000;
    let found = refused(cook_doc(&doc, &files(5.0)), "voxel_volume_too_large");
    assert!(found.location.contains("quarry"), "{}", found.location);
}

#[test]
fn too_many_volumes_fail_voxel_volume_too_large() {
    let mut doc = document();
    doc.voxel_volumes = (0..65)
        .map(|k| {
            let x = k * 10_000;
            VoxelVolumeSource::new(&format!("v{k}"), [x, -4000, 0], [x + 4000, 4000, 4000])
        })
        .collect();
    let found = refused(cook_doc(&doc, &files(5.0)), "voxel_volume_too_large");
    assert!(found.measured.contains("65"), "{}", found.measured);
}

#[test]
fn ground_through_the_top_or_the_bottom_fails_voxel_ground_outside_box() {
    for (low, high) in [(-30_000, -16_000), (3000, 12_000)] {
        let mut doc = quarry();
        doc.voxel_volumes[0].min_mm[1] = low;
        doc.voxel_volumes[0].max_mm[1] = high;
        let found = refused(cook_doc(&doc, &files(2.0)), "voxel_ground_outside_box");
        assert!(found.location.contains("quarry"), "{}", found.location);
    }
}

#[test]
fn a_tube_through_the_wall_fails_layer_crosses_voxel_volume() {
    let found = refused(cook_doc(&quarry(), &files(15.0)), "layer_crosses_voxel_volume");
    assert!(
        found.location.contains("quarry") && found.location.contains("tubes"),
        "{}",
        found.location
    );
}

#[test]
fn a_plug_inside_fails_blocker_in_voxel_volume() {
    let mut doc = quarry();
    doc.layers[0].blockers = vec![BlockerSource {
        passage: "tube".into(),
        from_s_m: 3.0,
        to_s_m: 6.0,
        initially_active: false,
    }];
    let found = refused(cook_doc(&doc, &files(5.0)), "blocker_in_voxel_volume");
    assert!(found.location.contains("quarry"), "{}", found.location);
}

#[test]
fn an_op_that_digs_the_seam_fails_voxel_ring_step() {
    let mut doc = quarry();
    doc.voxel_volumes[0].ops = Some("quarry.oplog".into());
    let files = files_with_ops(&[sphere(CsgMode::Carve, [9000, 0, 0], 2500)]);
    let found = refused(cook_doc(&doc, &files), "voxel_ring_step");
    assert!(found.location.contains("quarry"), "{}", found.location);
}

#[test]
fn a_field_over_the_cap_fails_voxel_over_budget() {
    let run = |cap: u64| {
        cook_with(&quarry(), &files(5.0), |inputs| {
            cook_with_voxel_cap(inputs, &[], cap)
        })
    };
    let need = cooked(&quarry(), &files(5.0)).report.voxels.resident_bytes;
    refused(run(need - 1), "voxel_over_budget");
    // Far over the cap the cook stops before it holds the whole field.
    refused(run(1024), "voxel_over_budget");
    let out = run(need).unwrap();
    assert_eq!(out.report.voxels.cap_bytes, need);
    assert_eq!(out.voxfield, cooked(&quarry(), &files(5.0)).voxfield);
}

#[test]
fn a_bad_volume_or_op_file_is_an_invalid_document() {
    let mut torn = files(5.0);
    torn.insert("quarry.oplog".into(), b"not an op log".to_vec());
    let mut doc = quarry();
    doc.voxel_volumes[0].ops = Some("quarry.oplog".into());
    let code = |r: Result<CookOutput, CookError>| match r {
        Ok(_) => panic!("the cook passed"),
        Err(e) => e.code(),
    };
    assert_eq!(code(cook_doc(&doc, &torn)), "meshlayers_invalid");
    let mut doc = quarry();
    doc.voxel_volumes[0].voxel_mm = 300;
    let ron = doc.to_ron();
    let refused = ron.is_err() || MeshLayersDocument::from_ron(&ron.unwrap()).is_err();
    assert!(refused, "300 mm is not a voxel edge");
}
