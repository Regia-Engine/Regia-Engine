// SPDX-License-Identifier: MPL-2.0
//! The levels a garment runs on (`docs/specs/55-cloth-and-soft-body.md` § 11.6) in a
//! [`ClothPreview`]: what a change of level shows, what a fault does, and how a coarser mesh takes
//! the state over. The learned solver runs on its CPU reference with untrained weights: zero weights
//! stay near the prediction, which is enough to watch the levels.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_core::math::{Isometry, Vec3};
use regia_physics::cloth::asset::{MapData, SimMeshInput};
use regia_physics::cloth::garment::GarmentSource;
use regia_physics::cloth::garment::build::{BodyPose, CookedGarment, ModelDomain};
use regia_physics::cloth::garment::learned_drive::LearnedDevice;
use regia_physics::cloth::learned::weights::ClothNetWeights;
use regia_physics::cloth::preview::GarmentLevel;
use regia_physics::cloth::{ClothError, ClothPreview, PreviewBody};

const DT: f32 = 1.0 / 60.0;

/// A square of `side` meters in the XY plane that hangs from its top row, with `cells` by `cells`
/// cells.
fn sheet(side: f32, cells: u32) -> SimMeshInput {
    let mut mesh = SimMeshInput::default();
    let at = |i: u32| side * i as f32 / cells as f32;
    for r in 0..=cells {
        mesh.positions
            .extend((0..=cells).map(|c| Vec3::new(at(c), -at(r), 0.0)));
    }
    let row = cells + 1;
    for r in 0..cells {
        for c in 0..cells {
            let v = r * row + c;
            mesh.triangles.push([v, v + row, v + 1]);
            mesh.triangles.push([v + 1, v + row, v + row + 1]);
        }
    }
    mesh
}

fn cooked(cells: u32, edit: impl FnOnce(&mut GarmentSource)) -> CookedGarment {
    let mut garment = GarmentSource::from_ron_str(
        r#"(
            format_version: 1,
            name: "sheet",
            solver: Xpbd,
            layers: [(
                name: "sheet",
                layer_index: 0,
                sim_mesh: (source: "sheet.glb", node: "Sheet"),
                pattern_rest: RestMesh3d,
                rest_dihedrals: Flat,
            )],
        )"#,
    )
    .expect("the garment loads");
    garment.layers[0].maps.insert(
        "pin".to_owned(),
        MapData::Sparse {
            default: 0.0,
            entries: (0..=cells).map(|v| (v, 1.0)).collect(),
        },
    );
    edit(&mut garment);
    CookedGarment::cook(&garment, &[sheet(0.4, cells)], None).expect("cooks")
}

fn preview(cells: u32) -> ClothPreview {
    ClothPreview::with_time_step(cooked(cells, |_| {}), PreviewBody::default(), DT).expect("previews")
}

/// A preview with the learned solver ready and in use.
fn learned(cells: u32) -> ClothPreview {
    let seeded = ClothNetWeights::seeded_random(1);
    let zeros = vec![0.0; seeded.values().len()];
    let weights = ClothNetWeights::new(zeros, seeded.meta().clone()).expect("weights of the right size");
    let mut preview = preview(cells);
    preview
        .enable_learned(&weights, &LearnedDevice::Reference)
        .expect("the reference runs anywhere");
    preview.set_level(GarmentLevel::LearnedGpu).expect("is enabled");
    preview
}

fn positions(preview: &ClothPreview) -> Vec<Vec3> {
    let mut out = vec![Vec3::ZERO; preview.particle_count()];
    preview.positions(&mut out).expect("sized");
    out
}

fn run(preview: &mut ClothPreview, steps: u32) {
    for _ in 0..steps {
        assert_eq!(preview.step(DT).expect("steps"), 1);
    }
}

fn moved_to(translation: Vec3) -> BodyPose {
    BodyPose {
        root: Isometry::from_translation(translation),
        joints: Vec::new(),
    }
}

/// The largest distance between the same vertex of two shapes.
fn apart(a: &[Vec3], b: &[Vec3]) -> f32 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).map(|(a, b)| a.distance(*b)).fold(0.0, f32::max)
}

#[test]
fn the_learned_level_needs_the_learned_solver() {
    let mut cloth = preview(4);
    assert_eq!(cloth.level(), GarmentLevel::XpbdLod);
    assert!(!cloth.has_learned());
    let refused = cloth.set_level(GarmentLevel::LearnedGpu);
    assert!(matches!(refused, Err(ClothError::Backend { .. })), "{refused:?}");
    assert_eq!(
        cloth.level(),
        GarmentLevel::XpbdLod,
        "a refused level changes nothing"
    );
    assert!(cloth.inject_fault().is_err());
    assert!(cloth.learned_status().is_none());

    let mut cloth = learned(4);
    assert!(cloth.has_learned() && cloth.learned_status().is_some());
    run(&mut cloth, 2);
    cloth.disable_learned();
    assert_eq!(cloth.level(), GarmentLevel::XpbdLod);
    run(&mut cloth, 2);
}

/// A swinging sheet goes to its skinned pose. Nothing jumps in the step of the change, and after ten
/// steps the difference is gone.
#[test]
fn a_change_of_level_fades_over_ten_steps() {
    let mut cloth = preview(6);
    // Moving the top row sideways swings the sheet away from its pose.
    for step in 1..=12 {
        cloth
            .set_pose(&moved_to(Vec3::Z * 0.02 * step as f32))
            .expect("a finite pose");
        run(&mut cloth, 1);
    }
    let before = positions(&cloth);
    cloth.set_level(GarmentLevel::Skinned).expect("needs nothing");
    assert!(
        apart(&before, &positions(&cloth)) < 1e-6,
        "the change itself shows nothing"
    );

    let pose: Vec<Vec3> = sheet(0.4, 6)
        .positions
        .iter()
        .map(|p| *p + Vec3::Z * 0.24)
        .collect();
    let start = apart(&before, &pose);
    assert!(start > 0.02, "the sheet was only {start} m from its pose");
    let mut left = start;
    for step in 1..=10_u32 {
        run(&mut cloth, 1);
        let now = apart(&positions(&cloth), &pose);
        let expected = start * (10 - step) as f32 / 10.0;
        assert!(
            (now - expected).abs() < 1e-5,
            "step {step}: {now} m, expected {expected} m"
        );
        assert!(now < left);
        left = now;
    }
    assert!(left < 1e-6);
}

#[test]
fn a_skinned_garment_stays_on_its_pose() {
    let mut cloth = preview(4);
    cloth.set_level(GarmentLevel::Skinned).expect("needs nothing");
    for step in 1..=20 {
        let root = Vec3::X * 0.1 * step as f32;
        cloth.set_pose(&moved_to(root)).expect("a finite pose");
        run(&mut cloth, 1);
        let pose: Vec<Vec3> = sheet(0.4, 4).positions.iter().map(|p| *p + root).collect();
        assert!(apart(&positions(&cloth), &pose) < 1e-6);
    }
    // Back in the solver it falls from the pose, not from where it was before.
    let pose = positions(&cloth);
    cloth.set_level(GarmentLevel::XpbdLod).expect("needs nothing");
    assert!(apart(&positions(&cloth), &pose) < 1e-6);
}

#[test]
fn an_injected_fault_puts_the_garment_on_its_pose_and_on_xpbd() {
    let mut cloth = learned(4);
    run(&mut cloth, 5);
    let mut faults = Vec::new();
    cloth.drain_faults(&mut faults);
    assert!(faults.is_empty(), "{faults:?}");

    cloth.inject_fault().expect("the learned solver is there");
    run(&mut cloth, 1);
    cloth.drain_faults(&mut faults);
    assert_eq!(faults.len(), 1, "{faults:?}");
    assert_eq!(faults[0].from, GarmentLevel::LearnedGpu);
    assert_eq!(faults[0].to, GarmentLevel::XpbdLod);
    assert_eq!(cloth.level(), GarmentLevel::XpbdLod);
    assert!(apart(&positions(&cloth), &sheet(0.4, 4).positions) < 1e-6);

    run(&mut cloth, 30);
    faults.clear();
    cloth.drain_faults(&mut faults);
    assert!(faults.is_empty(), "{faults:?}");
    assert!(positions(&cloth).iter().all(|p| p.is_finite()));

    // Back on the learned solver, the old fault is not reported a second time.
    cloth.set_level(GarmentLevel::LearnedGpu).expect("is enabled");
    run(&mut cloth, 5);
    cloth.drain_faults(&mut faults);
    assert!(faults.is_empty(), "{faults:?}");
    assert_eq!(cloth.level(), GarmentLevel::LearnedGpu);
}

#[test]
fn the_learned_level_repeats_bit_for_bit() {
    let digest = || {
        let mut cloth = learned(4);
        for step in 1..=20 {
            cloth
                .set_pose(&moved_to(Vec3::X * 0.01 * step as f32))
                .expect("a finite pose");
            run(&mut cloth, 1);
        }
        (cloth.replay_digest(), cloth.state_digest())
    };
    assert_eq!(digest(), digest());
}

/// A coarser mesh of the same sheet takes over in the middle of a swing.
#[test]
fn another_lod_takes_over_shape_and_motion() {
    let mut fine = preview(8);
    for step in 1..=12 {
        fine.set_pose(&moved_to(Vec3::Z * 0.02 * step as f32))
            .expect("a finite pose");
        run(&mut fine, 1);
    }
    let shape = positions(&fine);
    let mut coarse = preview(4);
    let map = coarse.garment().nearest_rest(fine.garment());
    // The vertices of the coarse sheet are every second one of the fine sheet.
    let expected: Vec<u32> = (0..5)
        .flat_map(|r| (0..5).map(move |c| 2 * r * 9 + 2 * c))
        .collect();
    assert_eq!(map, expected);

    coarse.adopt(&fine, &map).expect("the map fits");
    assert_eq!(coarse.level(), fine.level());
    let same: Vec<Vec3> = map.iter().map(|&i| shape[i as usize]).collect();
    assert!(apart(&positions(&coarse), &same) < 1e-5);
    // One step later both still move together: the coarse sheet kept the velocity.
    run(&mut fine, 1);
    run(&mut coarse, 1);
    let shape = positions(&fine);
    let same: Vec<Vec3> = map.iter().map(|&i| shape[i as usize]).collect();
    let off = apart(&positions(&coarse), &same);
    assert!(off < 5e-3, "the sheets are {off} m apart after a step");

    let mut wrong = map;
    wrong[0] = 81;
    let refused = preview(4).adopt(&fine, &wrong);
    assert!(
        matches!(
            refused,
            Err(ClothError::ParticleOutOfRange { index: 81, len: 81 })
        ),
        "{refused:?}"
    );
}

#[test]
fn a_garment_outside_the_training_ranges_names_the_value() {
    let domain = ModelDomain::default();
    let bind =
        |edit: fn(&mut GarmentSource)| cooked(4, edit).bind(None).expect("binds").outside_domain(&domain);
    assert_eq!(bind(|_| {}), None);
    for (map, value) in [("tri_ke", 5000.0), ("tri_ka", 9000.0), ("density", 2.0)] {
        let edit = |source: &mut GarmentSource| {
            source.layers[0].maps.insert(
                map.to_owned(),
                MapData::Sparse {
                    default: value,
                    entries: Vec::new(),
                },
            );
        };
        let reason = cooked(4, edit).bind(None).expect("binds").outside_domain(&domain);
        let reason = reason.unwrap_or_else(|| panic!("{map} {value} is outside"));
        assert!(reason.contains(map), "{reason}");
    }
    // The attachment stiffness counts once a vertex is attached.
    assert_eq!(
        bind(|garment| garment.learned_params.attach_stiffness = 1e5),
        None
    );
    let attach = bind(|garment| {
        garment.learned_params.attach_stiffness = 1e5;
        let half = MapData::Sparse {
            default: 0.5,
            entries: Vec::new(),
        };
        garment.layers[0].maps.insert("attach".to_owned(), half);
    })
    .expect("outside");
    assert!(attach.contains("attach_stiffness"), "{attach}");
}
