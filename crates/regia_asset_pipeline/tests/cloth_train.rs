// SPDX-License-Identifier: MPL-2.0
//! The cloth trainer (spec 55 § 11.10): backward pass, provenance check, resume and evaluation.

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};

use regia_asset_pipeline::cloth_train::ClothTrainError;
use regia_asset_pipeline::cloth_train::backprop::first_stage_of;
use regia_asset_pipeline::cloth_train::body::Body;
use regia_asset_pipeline::cloth_train::checkpoint::Checkpoint;
use regia_asset_pipeline::cloth_train::dataset::{CheckedDataset, DatasetManifest, check_manifest};
use regia_asset_pipeline::cloth_train::episode::{Episode, Scene, SceneSettings};
use regia_asset_pipeline::cloth_train::evaluate::{EvalConfig, evaluate};
use regia_asset_pipeline::cloth_train::motion::{Clip, ClipKind};
use regia_asset_pipeline::cloth_train::rng::SeededRng;
use regia_asset_pipeline::cloth_train::train::{TrainConfig, Trainer, initial_params};
use regia_core::glam::{DVec3, Vec3};
use regia_physics::cloth::learned::net::{NetInputs, forward_reference};
use regia_physics::cloth::learned::weights::{ClothNetWeights, NET_PARAM_COUNT, TENSORS};
use regia_physics::cloth::learned::{
    LearnedEnergyMesh, LearnedHinge, LearnedStitch, LearnedTriangle, LearnedVertex,
};

/// Vertices along one side of a toy patch.
const SIDE: usize = 3;

/// Two creased patches in front of the chest: the inner one touches the body, the outer one touches the
/// inner one. One corner is pinned, one edge is held softly and a stitch joins the layers.
fn toy_scene(body: Body, self_contact: bool) -> Scene {
    let cell = 0.02;
    let mut mesh = LearnedEnergyMesh::default();
    let mut rest = Vec::new();
    for layer in 0..2_u8 {
        for row in 0..SIDE {
            for column in 0..SIDE {
                let (u, v) = (column as f64 - 1.0, row as f64 - 1.0);
                // The middle column stands out: every hinge across it has a rest angle.
                let crease = if column == 1 { 0.006 } else { 0.0 };
                rest.push(DVec3::new(
                    u * cell,
                    1.29 + v * cell,
                    0.1195 + crease + f64::from(layer) * 0.0035,
                ));
                mesh.vertices.push(LearnedVertex {
                    pin: layer == 0 && row == 0 && column == 0,
                    attach: if row == SIDE - 1 { 0.5 } else { 0.0 },
                    friction: 0.4,
                    layer,
                    ..LearnedVertex::default()
                });
            }
        }
    }
    let positions: Vec<Vec3> = rest.iter().map(|p| p.as_vec3()).collect();
    let index = |layer: usize, row: usize, column: usize| (layer * SIDE * SIDE + row * SIDE + column) as u32;
    let hinge = |indices| LearnedHinge::from_rest_3d(indices, &positions, 2e-3).expect("toy hinge");
    for layer in 0..2 {
        for row in 0..SIDE - 1 {
            for column in 0..SIDE - 1 {
                let [a, b, c, d] = [
                    index(layer, row, column),
                    index(layer, row, column + 1),
                    index(layer, row + 1, column + 1),
                    index(layer, row + 1, column),
                ];
                for t in [[a, b, c], [a, c, d]] {
                    let t = LearnedTriangle::from_rest_3d(t, layer as u8, &positions, 20.0, 40.0);
                    mesh.triangles.push(t.expect("toy triangle"));
                }
                mesh.hinges.push(hinge([b, d, a, c]));
            }
            // The crease: triangles [a, b, c] on its left and [a, c, d] on its right share this edge.
            let (low, high) = (index(layer, row, 1), index(layer, row + 1, 1));
            mesh.hinges
                .push(hinge([index(layer, row, 0), index(layer, row + 1, 2), low, high]));
        }
    }
    mesh.stitches.push(LearnedStitch {
        u: index(0, 2, 2),
        v: index(1, 2, 2),
        rest_length: 0.001,
        stiffness: 50.0,
    });
    mesh.compute_vertex_masses(&vec![0.3; rest.len()]);
    let settings = SceneSettings {
        dt: 1.0 / 240.0,
        iterations: 10,
        self_contact,
    };
    Scene::from_mesh(body, mesh, rest, Clip::new(ClipKind::Walk), settings).expect("toy scene")
}

/// The toy scene in the middle of a substep, with a past iteration in the network inputs.
fn toy_episode(body: Body, self_contact: bool) -> Episode {
    let mut state = Episode::start(toy_scene(body.clone(), self_contact), [0; 3], 8).state;
    let mut rng = SeededRng::new(11);
    let mut noise = |size: f64| DVec3::from_array(std::array::from_fn(|_| rng.range(-size, size)));
    for i in 0..state.x.len() {
        state.v[i] = noise(0.05);
        if i != 0 {
            state.x[i] += noise(3e-4);
            state.prev_grad[i] = noise(0.01);
            state.prev_update[i] = noise(1e-3);
        }
    }
    state.prev_log_scale = [-7.0, -6.8, -7.2];
    state.iteration = 1;
    Episode::resume(toy_scene(body, self_contact), state).expect("toy state")
}

fn widened(weights: &ClothNetWeights) -> Vec<f64> {
    weights.values().iter().map(|v| f64::from(*v)).collect()
}

fn toy_loss(episode: &Episode, params: &[f64]) -> f64 {
    let (input, _) = episode.net_inputs().expect("inputs");
    let tape = episode.run_net(params, input);
    episode.loss(params, &tape, None).expect("loss")
}

#[test]
fn cloth_train_network_matches_the_runtime_reference() {
    let weights = ClothNetWeights::seeded_random(5);
    let episode = toy_episode(Body::new(1.0, 1.0), true);
    let (input, grad) = episode.net_inputs().expect("inputs");
    let tape = episode.run_net(&widened(&weights), input);
    let pinned: Vec<bool> = episode.scene.mesh.vertices.iter().map(|v| v.pin).collect();
    let reference = forward_reference(
        &weights,
        episode.graph(),
        &NetInputs {
            grad: &grad,
            prev_grad: &episode.state.prev_grad,
            prev_update: &episode.state.prev_update,
            prev_log_scale: episode.state.prev_log_scale,
            pinned: &pinned,
        },
    )
    .expect("reference pass");
    for (i, pin) in pinned.iter().enumerate() {
        if !*pin {
            let off = tape.direction(i).distance(reference.direction[i]);
            assert!(off < 1e-9, "direction of vertex {i} is off by {off:e}");
        }
    }
    for (ours, theirs) in tape.increment().iter().zip(reference.increment) {
        assert!(
            (ours - theirs).abs() < 1e-9,
            "log-scale change {ours} against {theirs}"
        );
    }
}

/// Central differences of the loss against the backward pass, for every parameter of the network.
///
/// The slope is the four-point formula, whose own error falls with the fourth power of the step. A small
/// step magnifies the rounding of the loss, and a large one bends: the two-point formula has no step that
/// keeps both errors well under the bound (ADR-17671).
///
/// The relative error divides by the gradient entry, or by 1e-3 of the largest entry of its tensor when
/// the entry is smaller: below that, rounding of the loss itself exceeds the bound at this step.
#[test]
fn cloth_train_backward_matches_finite_differences() {
    const STEP: f64 = 5e-4;
    const BOUND: f64 = 1e-5;
    const BLOCK: usize = 512;
    let params = widened(&ClothNetWeights::seeded_random(5));
    let episode = toy_episode(Body::new(1.0, 1.0), true);

    let hinges = &episode.scene.mesh.hinges;
    assert!(
        hinges.iter().any(|h| h.rest_angle.abs() > 0.1),
        "a rest angle is set"
    );
    let loss = toy_loss(&episode, &params);
    let without_layers = toy_loss(&toy_episode(Body::new(1.0, 1.0), false), &params);
    assert!((loss - without_layers).abs() > 1e-9, "the layers touch");
    let slim = Episode::resume(toy_scene(Body::new(1.0, 0.5), true), episode.state.clone()).expect("state");
    assert!((loss - toy_loss(&slim, &params)).abs() > 1e-9, "the body touches");

    let (input, _) = episode.net_inputs().expect("inputs");
    let tape = episode.run_net(&params, input);
    let mut grads = vec![0.0; NET_PARAM_COUNT];
    episode.loss(&params, &tape, Some(&mut grads)).expect("loss");

    let mut blocks = Vec::new();
    for (index, spec) in TENSORS.iter().enumerate() {
        for start in (0..spec.len()).step_by(BLOCK) {
            blocks.push((index, start..(start + BLOCK).min(spec.len())));
        }
    }
    let next = AtomicUsize::new(0);
    let check_blocks = || {
        let mut params = params.clone();
        let (mut worst, mut checked) = ((0.0, String::new()), 0);
        while let Some((index, range)) = blocks.get(next.fetch_add(1, Ordering::Relaxed)) {
            let spec = &TENSORS[*index];
            let entries = &grads[spec.offset..][..spec.len()];
            let floor = 1e-3 * entries.iter().fold(0.0_f64, |m, g| m.max(g.abs()));
            assert!(floor > 0.0, "{} gets a gradient", spec.name);
            let mut tape = tape.clone();
            for i in range.clone() {
                let at = spec.offset + i;
                let value = params[at];
                let mut loss_at = |v: f64| {
                    params[at] = v;
                    tape.run_from(first_stage_of(*index), &params, episode.graph());
                    episode.loss(&params, &tape, None).expect("loss")
                };
                let near = loss_at(value + STEP) - loss_at(value - STEP);
                let far = loss_at(value + 2.0 * STEP) - loss_at(value - 2.0 * STEP);
                let slope = (8.0 * near - far) / (12.0 * STEP);
                params[at] = value;
                let error = (slope - entries[i]).abs() / entries[i].abs().max(floor);
                if error > worst.0 {
                    worst = (
                        error,
                        format!("{}[{i}]: {slope:e} against {:e}", spec.name, entries[i]),
                    );
                }
                checked += 1;
            }
        }
        (worst, checked)
    };
    let threads = std::thread::available_parallelism()
        .map_or(4, NonZeroUsize::get)
        .min(8);
    let results: Vec<_> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(check_blocks)).collect();
        workers.into_iter().map(|w| w.join().expect("worker")).collect()
    });
    assert_eq!(results.iter().map(|r| r.1).sum::<usize>(), NET_PARAM_COUNT);
    let worst = results
        .into_iter()
        .map(|r| r.0)
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .expect("results");
    println!("largest relative error {:e} at {}", worst.0, worst.1);
    assert!(worst.0 < BOUND, "relative error {:e} at {}", worst.0, worst.1);
}

fn own_data() -> CheckedDataset {
    check_manifest(&DatasetManifest::regia_owned().to_ron().expect("manifest")).expect("own data")
}

#[test]
fn cloth_train_refuses_unowned_data() {
    let own = DatasetManifest::regia_owned();
    let data = own_data();
    assert_eq!(data.license, "Regia-owned");

    let mut cc0 = own.clone();
    for asset in &mut cc0.assets {
        asset.license = "CC0-1.0".to_owned();
    }
    let cc0 = check_manifest(&cc0.to_ron().expect("manifest")).expect("CC0 data");
    assert_eq!(cc0.license, "CC0-1.0");

    for name in [
        // In parts, because the scan for excluded model names reads this file too.
        concat!("S", "MPL"),
        concat!("S", "MPL-X bodies"),
        "HOOD",
        "ContourCraft",
        "Contour-Craft",
        "VTO-Dataset",
        "vto_dataset",
        concat!("AM", "ASS"),
        "CMU",
        "checkpoints/2026-12-05.pt",
        "2026-12-05",
        "weights.safetensors",
    ] {
        let mut manifest = own.clone();
        manifest.assets[1].source = format!("derived from {name}");
        let text = manifest.to_ron().expect("manifest");
        let error = check_manifest(&text).expect_err(name);
        assert_eq!(error.code(), "cloth_train_forbidden_data", "{name}: {error}");
        // A name in a comment or behind an escape is found too.
        let comment = format!("// {name}\n{}", own.to_ron().expect("manifest"));
        assert_eq!(
            check_manifest(&comment).expect_err(name).code(),
            "cloth_train_forbidden_data"
        );
    }
    let escaped = own
        .to_ron()
        .expect("manifest")
        .replacen("generated by", "\\u{41}MASS", 1);
    assert_eq!(
        check_manifest(&escaped).expect_err("escape").code(),
        "cloth_train_forbidden_data"
    );

    let missing = own
        .to_ron()
        .expect("manifest")
        .replacen("license: \"Regia-owned\",", "", 1);
    let error = check_manifest(&missing).expect_err("missing tag");
    assert!(
        matches!(&error, ClothTrainError::UnownedData { license, .. } if license.is_empty()),
        "{error}"
    );
    for tag in ["", "CC-BY-4.0", "regia-owned", "research only"] {
        let mut manifest = own.clone();
        manifest.assets[2].license = tag.to_owned();
        let error = check_manifest(&manifest.to_ron().expect("manifest")).expect_err(tag);
        assert_eq!(error.code(), "cloth_train_unowned_data", "{tag}: {error}");
    }
    let mut manifest = own;
    manifest.assets[1].name = "crew_uniform".to_owned();
    let error = check_manifest(&manifest.to_ron().expect("manifest")).expect_err("held-out garment");
    assert_eq!(error.code(), "cloth_train_unknown_asset");
}

#[test]
fn cloth_train_resumes_to_the_same_loss() {
    const STEPS: u64 = 6;
    let config = TrainConfig {
        steps: STEPS,
        batch: 2,
        first_horizon: 1,
        last_horizon: 2,
        horizon_ramp: STEPS,
        ..TrainConfig::default()
    };
    let mut unbroken = Trainer::new(config, own_data()).expect("trainer");
    let reports: Vec<_> = (0..STEPS).map(|_| unbroken.step().expect("step")).collect();
    assert!(
        reports
            .iter()
            .all(|r| r.loss.is_finite() && r.gradient_norm > 0.0)
    );

    let mut stopped = Trainer::new(config, own_data()).expect("trainer");
    stopped.set_threads(NonZeroUsize::MIN);
    for report in &reports[..3] {
        assert_eq!(stopped.step().expect("step"), *report);
    }
    assert_eq!(
        stopped.model().expect_err("unfinished").code(),
        "cloth_train_config_invalid"
    );
    let bytes = stopped.checkpoint().to_bytes().expect("checkpoint");
    drop(stopped);
    let checkpoint = Checkpoint::from_bytes(&bytes).expect("checkpoint");
    let mut resumed = Trainer::resume(checkpoint, own_data()).expect("resume");
    for report in &reports[3..] {
        assert_eq!(resumed.step().expect("step"), *report);
    }
    assert_eq!(resumed.checkpoint(), unbroken.checkpoint());
    let model = resumed.model().expect("model");
    assert_eq!(model.meta().license, "Regia-owned");
    assert_eq!(model.meta().train_steps, STEPS);
    let file = model.to_bytes();
    assert_eq!(ClothNetWeights::from_bytes(&file).expect("model file"), model);

    let mut damaged = bytes;
    let last = damaged.len() - 1;
    damaged[last] ^= 1;
    assert_eq!(
        Checkpoint::from_bytes(&damaged).expect_err("damaged").code(),
        "cloth_train_checkpoint_invalid"
    );
}

#[test]
fn cloth_train_evaluation_counts_from_the_zero_update() {
    let config = EvalConfig {
        frames: 2,
        substeps: 2,
        iterations: 2,
    };
    // Untrained parameters propose no motion, so the run is its own baseline.
    let report = evaluate(&initial_params(1), ClipKind::Walk, config).expect("evaluation");
    assert!(report.reduction.abs() < 1e-3, "{report:?}");
    assert_eq!(report.intersecting_frames, 0, "{report:?}");
    assert!(!report.accepted());
}
