// SPDX-License-Identifier: MPL-2.0
//! Fabrics in real units on the XPBD solver: what a preset says in g/m², µN·m and N/m is what the
//! simulated cloth shows on every mesh (`docs/specs/55-cloth-and-soft-body.md`), and garments are
//! sewn and frozen piece by piece.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_core::math::Vec3;
use regia_physics::cloth::asset::{MapData, SimMeshInput};
use regia_physics::cloth::fabric::{FABRICS, Fabric, FabricLayer, Interlining, fabric_by_name};
use regia_physics::cloth::garment::build::CookedGarment;
use regia_physics::cloth::garment::{GarmentLayerSource, GarmentSource, PatternRestKind, StitchDef};
use regia_physics::cloth::{ClothPreview, PreviewBody, SewPhase};

const DT: f32 = 1.0 / 60.0;
const GRAVITY: f32 = 9.81;

/// A garment with one layer per name, every map at its default.
fn garment(names: &[&str]) -> GarmentSource {
    let layers: String = names
        .iter()
        .map(|name| {
            format!(
                r#"(
                    name: "{name}",
                    layer_index: 0,
                    sim_mesh: (source: "{name}.glb", node: "{name}"),
                    pattern_rest: RestMesh3d,
                    rest_dihedrals: Flat,
                ),"#
            )
        })
        .collect();
    GarmentSource::from_ron_str(&format!(
        r#"(format_version: 1, name: "test", solver: Xpbd, layers: [{layers}])"#
    ))
    .expect("the garment loads")
}

fn pin(layer: &mut GarmentLayerSource, count: u32) {
    layer.maps.insert(
        "pin".to_owned(),
        MapData::Sparse {
            default: 0.0,
            entries: (0..count).map(|v| (v, 1.0)).collect(),
        },
    );
}

/// `columns` by `rows` cells spanned by `across` and `down` from `origin`; vertex `(c, r)` is
/// `r * (columns + 1) + c`. The diagonals alternate.
fn grid(origin: Vec3, across: Vec3, down: Vec3, columns: u32, rows: u32) -> SimMeshInput {
    let mut mesh = SimMeshInput::default();
    for r in 0..=rows {
        for c in 0..=columns {
            mesh.positions
                .push(origin + across * (c as f32 / columns as f32) + down * (r as f32 / rows as f32));
        }
    }
    let row = columns + 1;
    for r in 0..rows {
        for c in 0..columns {
            let v = r * row + c;
            if (r + c).is_multiple_of(2) {
                mesh.triangles.push([v, v + row, v + 1]);
                mesh.triangles.push([v + 1, v + row, v + row + 1]);
            } else {
                mesh.triangles.push([v, v + row, v + row + 1]);
                mesh.triangles.push([v, v + row + 1, v + 1]);
            }
        }
    }
    mesh
}

fn preview(garment: &GarmentSource, meshes: &[SimMeshInput], fabric: &FabricLayer) -> ClothPreview {
    let mut cooked = CookedGarment::cook(garment, meshes, None).expect("cooks");
    for layer in &garment.layers {
        cooked.set_fabric(&layer.name, fabric).expect("takes the fabric");
    }
    ClothPreview::new(cooked, PreviewBody::default()).expect("previews")
}

fn positions(preview: &ClothPreview) -> Vec<Vec3> {
    preview.solver().particles().iter().map(|p| p.position).collect()
}

fn run(preview: &mut ClothPreview, steps: u32) {
    for _ in 0..steps {
        assert_eq!(preview.step(DT).expect("steps"), 1);
    }
}

/// A fabric without hysteresis, so that its shape at rest has a closed form.
fn elastic(weight: f32, bending: f32) -> Fabric {
    Fabric {
        weight,
        bending,
        stretch_warp: 5000.0,
        stretch_weft: 5000.0,
        shear: 2000.0,
        poisson: 0.0,
        hysteresis: 0.0,
    }
}

/// Peirce's `tan θ / cos(θ/2)` of a strip clamped level, over the `L³ / 8c³` of its fabric. The chord
/// from the clamp to the tip falls by `θ`, and `c = (D / w g)^(1/3)` is the bending length.
fn droop_ratio(fabric: &Fabric, length: f32, cells: u32) -> f32 {
    const WIDTH: f32 = 0.03;
    // The two pinned rows hold the angle, and the clamp is halfway between them.
    let cell = length / (cells as f32 - 0.5);
    let columns = (WIDTH / cell).round() as u32;
    let mesh = grid(
        Vec3::ZERO,
        Vec3::X * WIDTH,
        Vec3::Z * (cell * cells as f32),
        columns,
        cells,
    );
    let mut source = garment(&["strip"]);
    source.xpbd_fallback.damping = 20.0;
    // The cells of the finest strip are 3 mm: bending converges slowly there, and
    // only a converged solve shows the shape at rest.
    source.xpbd_fallback.substeps = 128;
    source.xpbd_fallback.iterations = 8;
    pin(&mut source.layers[0], 2 * (columns + 1));
    let mut preview = preview(&source, &[mesh], &FabricLayer::from(*fabric));
    let tip = |preview: &ClothPreview| {
        let all = positions(preview);
        let end = &all[all.len() - columns as usize - 1..];
        end.iter().sum::<Vec3>() / end.len() as f32
    };
    run(&mut preview, 90);
    let before = tip(&preview);
    run(&mut preview, 10);
    let tip = tip(&preview);
    assert!((tip.y - before.y).abs() < 1e-3 * length, "the strip still moves");

    let chord = (-tip.y).atan2(tip.z - 0.5 * cell);
    let bending_length = (fabric.bending * 1e-6 / (fabric.weight * 1e-3 * GRAVITY)).cbrt();
    let expected = (length / bending_length).powi(3) / 8.0;
    let ratio = chord.tan() / (0.5 * chord).cos() / expected;
    println!("droop at {cells} cells of {cell} m over the bending-length formula: {ratio}");
    ratio
}

#[test]
fn fabric_drape_is_resolution_independent() {
    let fabric = elastic(400.0, 490.0);
    for cells in [8, 12, 18] {
        let ratio = droop_ratio(&fabric, 0.05, cells);
        assert!((ratio - 1.0).abs() < 0.05, "{cells} cells: {ratio}");
    }
}

#[test]
fn fabric_mass_matches_weight() {
    let fabric = fabric_by_name("denim").unwrap().fabric;
    let interlining = Interlining {
        weight: 60.0,
        bending: 40.0,
    };
    for (columns, rows) in [(3, 5), (9, 14)] {
        let mesh = grid(Vec3::ZERO, Vec3::X * 0.3, Vec3::Z * 0.5, columns, rows);
        for (lining, weight) in [
            (None, fabric.weight),
            (Some(interlining), fabric.weight + interlining.weight),
        ] {
            let layer = FabricLayer {
                fabric,
                interlining: lining,
            };
            let preview = preview(&garment(&["panel"]), std::slice::from_ref(&mesh), &layer);
            let mass: f32 = preview
                .solver()
                .particles()
                .iter()
                .map(|p| 1.0 / p.inv_mass)
                .sum();
            let expected = 0.3 * 0.5 * weight / 1000.0;
            assert!((mass / expected - 1.0).abs() < 1e-4, "{mass} kg, not {expected}");
        }
    }
}

/// The strain in the middle of a strip that hangs from its top row, with the pull along the warp or
/// along the weft. The half of the strip below the middle is the load.
fn strain_at_middle(fabric: &Fabric, length: f32, along_warp: bool) -> f32 {
    const WIDTH: f32 = 0.1;
    let (columns, rows) = (4, 16);
    let mut mesh = grid(Vec3::ZERO, Vec3::X * WIDTH, Vec3::NEG_Y * length, columns, rows);
    // The warp runs along V of the pattern.
    mesh.uvs = mesh
        .positions
        .iter()
        .map(|p| if along_warp { [p.x, p.y] } else { [p.y, p.x] })
        .collect();
    let mut source = garment(&["strip"]);
    source.xpbd_fallback.damping = 10.0;
    source.xpbd_fallback.substeps = 16;
    source.xpbd_fallback.iterations = 16;
    source.layers[0].pattern_rest = PatternRestKind::UvPattern {
        uv_set: 0,
        meters_per_uv: 1.0,
    };
    pin(&mut source.layers[0], columns + 1);
    let mut preview = preview(&source, &[mesh], &FabricLayer::from(*fabric));
    run(&mut preview, 180);
    let all = positions(&preview);
    let row = columns + 1;
    let height = |r: u32| (0..row).map(|c| all[(r * row + c) as usize].y).sum::<f32>() / row as f32;
    // The strain falls evenly down the strip, so its mean around the middle is the strain there.
    let (from, to) = (rows / 2 - 2, rows / 2 + 2);
    (height(from) - height(to)) / (length * (to - from) as f32 / rows as f32) - 1.0
}

/// A stitch between vertex `a` of the first layer and `b` of the second.
fn seam(a: u32, b: u32, stiffness: f32) -> StitchDef {
    StitchDef {
        a_layer: 0,
        a_vertex: a,
        b_layer: 1,
        b_vertex: b,
        rest_length: 0.0,
        stiffness: Some(stiffness),
        weld: false,
    }
}

#[test]
fn fabric_warp_and_weft_stretch_differ() {
    const LENGTH: f32 = 0.4;
    // As heavy as sheet rubber: the strip pulls on its own middle like a laboratory clamp would.
    let fabric = Fabric {
        stretch_warp: 2000.0,
        stretch_weft: 800.0,
        shear: 300.0,
        ..elastic(4000.0, 5.0)
    };
    let pull = fabric.weight * 1e-3 * GRAVITY * 0.5 * LENGTH;
    for (along_warp, stiffness) in [(true, fabric.stretch_warp), (false, fabric.stretch_weft)] {
        let strain = strain_at_middle(&fabric, LENGTH, along_warp);
        let expected = pull / stiffness;
        println!("warp {along_warp}: strain {strain}, {expected} expected");
        assert!((strain / expected - 1.0).abs() < 0.05, "{strain} vs {expected}");
    }
}

const SEAM_COLUMNS: u32 = 6;
const SEAM_ROWS: u32 = 6;

/// Two hanging panels, the first pinned along its top, the second 4 cm below it and joined to it by a
/// seam alone.
fn two_panels() -> (GarmentSource, Vec<SimMeshInput>) {
    let panel = |top: f32| {
        grid(
            Vec3::Y * top,
            Vec3::X * 0.18,
            Vec3::NEG_Y * 0.18,
            SEAM_COLUMNS,
            SEAM_ROWS,
        )
    };
    let mut source = garment(&["upper", "lower"]);
    pin(&mut source.layers[0], SEAM_COLUMNS + 1);
    let last = SEAM_ROWS * (SEAM_COLUMNS + 1);
    source.stitches = (0..=SEAM_COLUMNS).map(|c| seam(last + c, c, 5000.0)).collect();
    (source, vec![panel(0.22), panel(0.0)])
}

fn widest_gap(preview: &ClothPreview, stitches: &[StitchDef]) -> f32 {
    let all = positions(preview);
    let (a, b) = (
        preview.layer_particles("upper").unwrap(),
        preview.layer_particles("lower").unwrap(),
    );
    stitches
        .iter()
        .map(|s| all[a[s.a_vertex as usize]].distance(all[b[s.b_vertex as usize]]))
        .fold(0.0, f32::max)
}

#[test]
fn sew_closes_seams_then_settles() {
    let (source, meshes) = two_panels();
    let fabric = FabricLayer::from(fabric_by_name("light_cotton").unwrap().fabric);
    let sew = || {
        let mut preview = preview(&source, &meshes, &fabric);
        preview.sew().expect("has seams");
        let start = positions(&preview);
        let lowest = |all: &[Vec3]| all.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
        assert!(widest_gap(&preview, &source.stitches) > 0.039);
        let mut closing = 0;
        while preview.sew_report().unwrap().phase == SewPhase::Closing {
            // Without gravity nothing falls below where it was laid out.
            assert!(
                lowest(&positions(&preview)) > lowest(&start) - 1e-3,
                "it falls while sewing"
            );
            run(&mut preview, 1);
            closing += 1;
            assert!(closing < 600, "the seams do not close");
        }
        let gap = widest_gap(&preview, &source.stitches);
        println!("closed after {closing} steps, widest gap {gap} m");
        assert!(gap < 1e-3, "gravity comes on over a gap of {gap} m");
        let mut settling = 0;
        while preview.sew_report().unwrap().phase != SewPhase::Settled {
            run(&mut preview, 1);
            settling += 1;
            assert!(settling < 1800, "the garment does not settle");
        }
        let report = preview.sew_report().unwrap();
        let gap = widest_gap(&preview, &source.stitches);
        println!("settled after {settling} more steps, widest gap {gap} m");
        assert!(gap < 1e-3, "the seam opened to {gap} m");
        assert!((report.gap_m - gap).abs() < 1e-6);
        // The seam carries the lower panel.
        assert!(lowest(&positions(&preview)) < 0.22 - 0.35);
        preview.state_digest()
    };
    assert_eq!(sew(), sew());
}

#[test]
fn frozen_piece_does_not_move_while_another_sews() {
    let (mut source, mut meshes) = two_panels();
    // A piece with nothing to hold it but the freeze.
    let mut collar = source.layers[1].clone();
    collar.name = "collar".to_owned();
    source.layers.push(collar);
    meshes.push(grid(
        Vec3::new(0.0, 0.3, 0.1),
        Vec3::X * 0.18,
        Vec3::Z * 0.06,
        6,
        2,
    ));
    let fabric = FabricLayer::from(fabric_by_name("wool_coat").unwrap().fabric);
    let sew = || {
        let mut preview = preview(&source, &meshes, &fabric);
        run(&mut preview, 10);
        preview.freeze("collar").expect("is a layer");
        let collar = preview.layer_particles("collar").unwrap().to_vec();
        let held = |preview: &ClothPreview| {
            let all = positions(preview);
            collar.iter().map(|&i| all[i]).collect::<Vec<_>>()
        };
        let before = held(&preview);
        preview.sew().expect("has seams");
        for _ in 0..240 {
            run(&mut preview, 1);
            assert_eq!(held(&preview), before);
        }
        assert_ne!(preview.sew_report().unwrap().phase, SewPhase::Closing);
        let sewn = positions(&preview);
        preview.thaw("collar").expect("is a layer");
        run(&mut preview, 10);
        assert!(held(&preview)[0].y < before[0].y - 0.01, "a thawed piece falls");
        sewn
    };
    let (first, second) = (sew(), sew());
    assert_eq!(first, second);
    assert_eq!(
        preview(&source, &meshes, &fabric)
            .freeze("sleeve")
            .unwrap_err()
            .code(),
        "cloth_bad_param"
    );
}

/// Bending friction holds a fold that the elastic part alone would open.
#[test]
fn hysteresis_keeps_part_of_a_fold() {
    let sag = |hysteresis: f32| {
        let fabric = Fabric {
            hysteresis,
            ..elastic(200.0, 60.0)
        };
        let mesh = grid(Vec3::ZERO, Vec3::X * 0.03, Vec3::Z * 0.044, 6, 11);
        let mut source = garment(&["strip"]);
        source.xpbd_fallback.damping = 20.0;
        source.xpbd_fallback.substeps = 32;
        source.xpbd_fallback.iterations = 4;
        pin(&mut source.layers[0], 14);
        let mut preview = preview(&source, &[mesh], &FabricLayer::from(fabric));
        run(&mut preview, 150);
        -positions(&preview).last().unwrap().y
    };
    let (free, rubbing) = (sag(0.0), sag(1.0));
    println!("sag {free} m without bending friction, {rubbing} m with");
    assert!(rubbing > 0.0 && rubbing < 0.8 * free);
}

#[test]
fn every_fabric_runs_and_its_name_is_found() {
    for row in &FABRICS {
        assert_eq!(fabric_by_name(row.name).unwrap().name, row.name);
        let mesh = grid(Vec3::ZERO, Vec3::X * 0.2, Vec3::Z * 0.2, 6, 6);
        let mut source = garment(&["cloth"]);
        pin(&mut source.layers[0], 1);
        let mut preview = preview(&source, &[mesh], &FabricLayer::from(row.fabric));
        run(&mut preview, 120);
        assert!(
            positions(&preview)
                .iter()
                .all(|p| p.is_finite() && p.length() < 0.5)
        );
    }
    let err = fabric_by_name("mithril").unwrap_err();
    assert_eq!(err.code(), "cloth_fabric_unknown");
    assert!(err.to_string().contains("denim"));
}
