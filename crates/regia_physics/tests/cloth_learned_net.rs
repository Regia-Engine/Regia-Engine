// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for the learned cloth network, solver loop and guard
//! (spec 55 §§ 11.2, 11.4, 11.6, 11.8, 11.13).
//!
//! Every fixture uses seeded random weights generated in the test; no trained weights are read.
//! The solver and guard scenarios are written once against [`Garment`] and run on the CPU
//! reference here and on the GPU solver in `gpu_tests` (feature `cloth-gpu`).

use glam::{DVec3, Vec3};
use regia_physics::cloth::learned::guard::{SOLVER_FAULT_CODE, SolverFault};
use regia_physics::cloth::learned::net::{
    NET_F16_SHADERS, NET_SHADERS, NetGraph, NetInputs, f16_shader_variant, forward_reference,
};
use regia_physics::cloth::learned::solver::{
    CpuLearnedSolver, LearnedAttachment, LearnedSolverParams, LearnedSolverStats, LearnedVertexConstraint,
    replay_digest,
};
use regia_physics::cloth::learned::weights::{
    ClothNetPrecision, ClothNetWeights, NET_PARAM_COUNT, TENSOR_COUNT, TENSORS,
};
use regia_physics::cloth::learned::{
    DEFAULT_DENSITY, DEFAULT_EDGE_KE, DEFAULT_STITCH_STIFFNESS, DEFAULT_TRI_KA, DEFAULT_TRI_KE,
    FLAG_EXPLOSION, FLAG_NON_FINITE, LearnedEnergyMesh, LearnedHinge, LearnedStitch, LearnedTriangle,
    LearnedVertex, MAX_STORAGE_BUFFERS_PER_STAGE, WORKGROUP_SIZE,
};

/// Seed of the weights every solver fixture uses.
const WEIGHT_SEED: u64 = 0x5EED_C107;

/// Builds a garment of `layers` stacked `cols` × `rows` grids: the two top corners of layer 0 are
/// pinned, the rest of its top row is softly attached, every cell has two triangles and a hinge on
/// its diagonal, and stitches add graph edges that no triangle has. Returns the mesh and its rest
/// positions.
fn build_garment(cols: usize, rows: usize, layers: usize) -> (LearnedEnergyMesh, Vec<Vec3>) {
    assert!(cols >= 3 && rows >= 2 && layers >= 1);
    let per_layer = cols * rows;
    let cell = 0.1_f32;
    let mut rest = Vec::with_capacity(per_layer * layers);
    let mut vertices = Vec::with_capacity(per_layer * layers);
    for layer in 0..layers {
        for r in 0..rows {
            for c in 0..cols {
                let wave = 0.01 * (c as f32 * 1.3 + r as f32 * 0.7).sin();
                rest.push(Vec3::new(
                    c as f32 * cell,
                    -(r as f32) * cell,
                    layer as f32 * 0.015 + wave,
                ));
                let pin = layer == 0 && r == 0 && (c == 0 || c == cols - 1);
                vertices.push(LearnedVertex {
                    attach: if layer == 0 && r == 0 && !pin { 0.25 } else { 0.0 },
                    pin,
                    layer: layer as u8,
                    ..LearnedVertex::default()
                });
            }
        }
    }

    let mut triangles = Vec::new();
    let mut hinges = Vec::new();
    for layer in 0..layers {
        let base = layer * per_layer;
        for r in 0..rows - 1 {
            for c in 0..cols - 1 {
                let v00 = (base + r * cols + c) as u32;
                let v10 = v00 + 1;
                let v01 = (base + (r + 1) * cols + c) as u32;
                let v11 = v01 + 1;
                for indices in [[v00, v10, v11], [v00, v11, v01]] {
                    triangles.push(
                        LearnedTriangle::from_rest_3d(
                            indices,
                            layer as u8,
                            &rest,
                            DEFAULT_TRI_KE,
                            DEFAULT_TRI_KA,
                        )
                        .expect("rest triangle has area"),
                    );
                }
                hinges.push(
                    LearnedHinge::from_rest_3d([v10, v01, v00, v11], &rest, DEFAULT_EDGE_KE * 3.0)
                        .expect("rest hinge has two wings"),
                );
            }
        }
    }

    // A tack across the second row of layer 0, and seams between stacked layers.
    let tack = (cols as u32, (2 * cols - 1) as u32);
    let mut stitches = vec![LearnedStitch {
        u: tack.0,
        v: tack.1,
        rest_length: rest[tack.0 as usize].distance(rest[tack.1 as usize]),
        stiffness: DEFAULT_STITCH_STIFFNESS * 0.5,
    }];
    for layer in 1..layers {
        for local in [1, per_layer - 1] {
            stitches.push(LearnedStitch {
                u: ((layer - 1) * per_layer + local) as u32,
                v: (layer * per_layer + local) as u32,
                rest_length: 0.015,
                stiffness: DEFAULT_STITCH_STIFFNESS,
            });
        }
    }

    let mut mesh = LearnedEnergyMesh {
        vertices,
        triangles,
        hinges,
        stitches,
        tets: Vec::new(),
    };
    let densities = vec![DEFAULT_DENSITY; mesh.vertices.len()];
    mesh.compute_vertex_masses(&densities);
    mesh.validate().expect("fixture garment is valid");
    (mesh, rest)
}

/// Pose targets at substep `step`: the rest shape swaying a little.
fn targets_at(rest: &[Vec3], step: usize) -> Vec<Vec3> {
    let t = step as f32;
    let sway = Vec3::new(0.004 * (0.05 * t).sin(), 0.0, 0.004 * (0.07 * t).cos());
    rest.iter().map(|p| *p + sway).collect()
}

/// Nodal wind forces at substep `step`.
fn wind_at(count: usize, step: usize) -> Vec<Vec3> {
    let t = step as f32;
    (0..count)
        .map(|i| Vec3::new(0.0, 0.0, 1.0e-3 * (0.11 * t + i as f32 * 0.5).sin()))
        .collect()
}

/// Index of the first vertex that is not pinned.
fn first_free_vertex(mesh: &LearnedEnergyMesh) -> usize {
    mesh.vertices
        .iter()
        .position(|v| !v.pin)
        .expect("garment has a free vertex")
}

/// State of one garment after a substep.
struct Snapshot {
    positions: Vec<[f32; 3]>,
    velocities: Vec<[f32; 3]>,
    stats: LearnedSolverStats,
}

impl Snapshot {
    fn digest(&self) -> u64 {
        replay_digest(&self.positions, &self.velocities, self.stats.steps)
    }

    fn all_finite(&self) -> bool {
        self.positions
            .iter()
            .chain(&self.velocities)
            .flatten()
            .all(|c| c.is_finite())
    }
}

/// One garment's solver, on either device kind.
trait Garment {
    fn step(&mut self, targets: &[Vec3], wind: &[Vec3]);
    fn poison(&mut self, vertex: usize);
    fn kick(&mut self, vertex: usize, impulse: Vec3);
    fn snapshot(&self) -> Snapshot;
}

struct CpuGarment(CpuLearnedSolver);

impl CpuGarment {
    fn new(mesh: &LearnedEnergyMesh, rest: &[Vec3], iterations: u32) -> Self {
        let params = LearnedSolverParams {
            iterations,
            ..LearnedSolverParams::default()
        };
        let weights = ClothNetWeights::seeded_random(WEIGHT_SEED);
        Self(CpuLearnedSolver::new(mesh, &weights, params, rest).expect("solver accepts the fixture"))
    }
}

impl Garment for CpuGarment {
    fn step(&mut self, targets: &[Vec3], wind: &[Vec3]) {
        self.0.step(targets, wind).expect("substep inputs are valid");
    }

    fn poison(&mut self, vertex: usize) {
        assert!(self.0.set_position(vertex, DVec3::new(f64::NAN, 0.0, 0.0)));
    }

    fn kick(&mut self, vertex: usize, impulse: Vec3) {
        self.0.apply_impulse(vertex, impulse).expect("vertex is in range");
    }

    fn snapshot(&self) -> Snapshot {
        let narrow =
            |values: &[DVec3]| -> Vec<[f32; 3]> { values.iter().map(|v| v.as_vec3().to_array()).collect() };
        let snapshot = Snapshot {
            positions: narrow(self.0.positions()),
            velocities: narrow(self.0.velocities()),
            stats: self.0.stats(),
        };
        assert_eq!(snapshot.digest(), self.0.replay_digest());
        snapshot
    }
}

/// Two fresh runs of `steps` substeps must end in the same state, digest and counters.
fn replay_scenario<G: Garment>(rest: &[Vec3], steps: usize, make: impl Fn() -> G) {
    let run = || {
        let mut garment = make();
        let start = garment.snapshot().digest();
        for step in 0..steps {
            garment.step(&targets_at(rest, step), &wind_at(rest.len(), step));
        }
        (start, garment.snapshot())
    };
    let (start_a, a) = run();
    let (start_b, b) = run();
    assert_eq!(start_a, start_b);
    assert_eq!(a.stats.steps, steps as u64);
    assert!(a.all_finite(), "replay run produced a non-finite value");
    assert_ne!(a.digest(), start_a, "the garment never moved");
    assert_eq!(a.digest(), b.digest(), "two fresh runs on one device differ");
    assert_eq!(a.positions, b.positions);
    assert_eq!(a.velocities, b.velocities);
    assert_eq!(a.stats, b.stats);
}

fn assert_reset_to_pose(label: &str, snapshot: &Snapshot, targets: &[Vec3]) {
    assert!(
        snapshot.all_finite(),
        "{label}: non-finite output after the guard"
    );
    let pose: Vec<[f32; 3]> = targets.iter().map(|t| t.to_array()).collect();
    assert_eq!(
        snapshot.positions, pose,
        "{label}: garment is not at its skinned pose"
    );
    assert!(
        snapshot.velocities.iter().flatten().all(|c| *c == 0.0),
        "{label}: velocities were not zeroed"
    );
}

/// A NaN vertex and a 1e6 N·s impulse each trip their own flag on the substep they enter, the
/// faulted garment comes out finite at its pose, and a sibling garment on the same device ends
/// exactly where a run without the faulted garment ends.
fn guard_scenario<G: Garment>(mesh: &LearnedEnergyMesh, rest: &[Vec3], make: impl Fn() -> G) {
    assert_eq!(SolverFault::NonFinite.code(), SOLVER_FAULT_CODE);
    assert_eq!(SolverFault::Explosion.code(), "cloth_solver_fault");
    assert_eq!(SolverFault::NonFinite.reason(), "nan_guard");
    assert_eq!(SolverFault::Explosion.reason(), "explosion_guard");

    let free = first_free_vertex(mesh);
    let n = rest.len();
    let mut control = make();
    for step in 0..3 {
        control.step(&targets_at(rest, step), &wind_at(n, step));
    }
    let control_end = control.snapshot();
    assert_eq!(control_end.stats.last_fault, None);
    assert_eq!(
        control_end.stats.nan_faults + control_end.stats.explosion_faults,
        0
    );

    let mut faulty = make();
    let mut sibling = make();
    for garment in [&mut faulty, &mut sibling] {
        garment.step(&targets_at(rest, 0), &wind_at(n, 0));
    }
    let clean = faulty.snapshot();
    assert_eq!(clean.stats.last_fault, None);
    assert_eq!(clean.stats.last_flags & (FLAG_NON_FINITE | FLAG_EXPLOSION), 0);

    // A NaN position is caught on the substep that reads it.
    faulty.poison(free);
    for garment in [&mut faulty, &mut sibling] {
        garment.step(&targets_at(rest, 1), &wind_at(n, 1));
    }
    let after_nan = faulty.snapshot();
    assert_eq!(after_nan.stats.last_fault, Some(SolverFault::NonFinite));
    assert_ne!(after_nan.stats.last_flags & FLAG_NON_FINITE, 0);
    assert_eq!(after_nan.stats.nan_faults, 1);
    assert_eq!(after_nan.stats.explosion_faults, 0);
    assert_eq!(after_nan.stats.steps, 2);
    assert_reset_to_pose("nan", &after_nan, &targets_at(rest, 1));

    // So is a huge impulse, as an explosion and not as a second NaN fault.
    faulty.kick(free, Vec3::new(0.0, 1.0e6, 0.0));
    for garment in [&mut faulty, &mut sibling] {
        garment.step(&targets_at(rest, 2), &wind_at(n, 2));
    }
    let after_impulse = faulty.snapshot();
    assert_eq!(after_impulse.stats.last_fault, Some(SolverFault::Explosion));
    assert_ne!(after_impulse.stats.last_flags & FLAG_EXPLOSION, 0);
    assert_eq!(after_impulse.stats.last_flags & FLAG_NON_FINITE, 0);
    assert_eq!(after_impulse.stats.nan_faults, 1);
    assert_eq!(after_impulse.stats.explosion_faults, 1);
    assert_reset_to_pose("impulse", &after_impulse, &targets_at(rest, 2));

    // The sibling never saw either fault.
    let sibling_end = sibling.snapshot();
    assert_eq!(sibling_end.stats, control_end.stats);
    assert_eq!(sibling_end.positions, control_end.positions);
    assert_eq!(sibling_end.velocities, control_end.velocities);
    assert_eq!(sibling_end.digest(), control_end.digest());

    // The faulted garment keeps simulating from its pose.
    faulty.step(&targets_at(rest, 3), &wind_at(n, 3));
    let recovered = faulty.snapshot();
    assert_eq!(recovered.stats.last_fault, None);
    assert_eq!(recovered.stats.nan_faults, 1);
    assert_eq!(recovered.stats.explosion_faults, 1);
    assert!(recovered.all_finite());
}

/// Deterministic test values in `[-1, 1)`.
fn seeded_unit(state: &mut u64) -> f32 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    ((*state >> 40) as f32 / (1_u64 << 23) as f32) - 1.0
}

fn seeded_vectors(seed: u64, count: usize, magnitude: f32) -> Vec<[f32; 3]> {
    let mut state = seed;
    (0..count)
        .map(|_| {
            [
                magnitude * seeded_unit(&mut state),
                magnitude * seeded_unit(&mut state),
                magnitude * seeded_unit(&mut state),
            ]
        })
        .collect()
}

fn widen(values: &[[f32; 3]]) -> Vec<DVec3> {
    values.iter().map(|v| Vec3::from_array(*v).as_dvec3()).collect()
}

#[test]
fn cloth_net_parameter_count_is_113574() {
    assert_eq!(NET_PARAM_COUNT, 113_574);
    assert_eq!(TENSORS.len(), TENSOR_COUNT);
    let mut offset = 0_usize;
    for spec in &TENSORS {
        assert_eq!(spec.offset, offset, "{}: tensors are not contiguous", spec.name);
        assert_eq!(spec.len(), spec.rows * spec.cols);
        offset += spec.len();
    }
    assert_eq!(offset, 113_574);

    let weights = ClothNetWeights::seeded_random(1);
    assert_eq!(weights.parameter_count(), 113_574);
    assert_eq!(weights.values().len(), 113_574);
    let reloaded = ClothNetWeights::from_bytes(&weights.to_bytes()).expect("a written file loads");
    assert_eq!(reloaded, weights);

    // One parameter short or over is refused.
    for count in [113_573, 113_575] {
        let refused = ClothNetWeights::new(vec![0.0; count], weights.meta().clone());
        assert_eq!(refused.map_err(|e| e.code()), Err("clothnet_invalid"));
    }
}

#[test]
fn cloth_net_refuses_wrong_hash() {
    let weights = ClothNetWeights::seeded_random(2);
    let bytes = weights.to_bytes();
    let hash = ClothNetWeights::file_hash_hex(&bytes);
    assert_eq!(hash.len(), 64);
    let loaded = ClothNetWeights::from_bytes_with_hash(&bytes, &hash).expect("the matching hash loads");
    assert_eq!(loaded, weights);
    let upper = hash.to_ascii_uppercase();
    assert!(ClothNetWeights::from_bytes_with_hash(&bytes, &upper).is_ok());

    // A different expected hash is refused before anything is parsed.
    let first = if hash.starts_with('0') { "1" } else { "0" };
    let wrong = format!("{first}{}", &hash[1..]);
    let refused = ClothNetWeights::from_bytes_with_hash(&bytes, &wrong).expect_err("a wrong hash is refused");
    assert_eq!(refused.code(), "clothnet_hash_mismatch");

    // So is a file whose bytes changed after the hash was taken.
    let mut tampered = bytes.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0x01;
    let refused =
        ClothNetWeights::from_bytes_with_hash(&tampered, &hash).expect_err("changed bytes are refused");
    assert_eq!(refused.code(), "clothnet_hash_mismatch");
    let refused = ClothNetWeights::from_bytes_with_hash(&[], &hash).expect_err("an empty file is refused");
    assert_eq!(refused.code(), "clothnet_hash_mismatch");
}

#[test]
fn cloth_net_reference_follows_vertex_relabeling() {
    // Reversing the vertex order must reverse the directions and leave the increments alone: the
    // network only sees the mesh through its graph.
    let (mesh, _rest) = build_garment(3, 3, 1);
    let n = mesh.vertices.len();
    let weights = ClothNetWeights::seeded_random(3);
    let graph = NetGraph::from_mesh(&mesh).expect("fixture graph");
    let pinned: Vec<bool> = mesh.vertices.iter().map(|v| v.pin).collect();
    let grad = widen(&seeded_vectors(11, n, 2.0));
    let prev_grad = widen(&seeded_vectors(12, n, 1.0));
    let prev_update = widen(&seeded_vectors(13, n, 1.0e-3));
    let prev_log_scale = [-6.5, -7.0, -5.5];
    let out = forward_reference(
        &weights,
        &graph,
        &NetInputs {
            grad: &grad,
            prev_grad: &prev_grad,
            prev_update: &prev_update,
            prev_log_scale,
            pinned: &pinned,
        },
    )
    .expect("reference forward pass");
    assert!(!out.non_finite);
    assert!(out.direction.iter().all(|d| d.abs().max_element() < 1.0));
    assert!(out.increment.iter().all(|z| *z > -3.0 && *z < 1.0));

    let flip = |i: usize| n - 1 - i;
    let mut edges = Vec::new();
    for i in 0..n {
        for &j in graph.neighbors(i) {
            if (i as u32) < j {
                edges.push((flip(i) as u32, flip(j as usize) as u32));
            }
        }
    }
    let flipped_graph = NetGraph::from_edges(n, &edges).expect("relabeled graph");
    let reversed = |values: &[DVec3]| -> Vec<DVec3> { values.iter().rev().copied().collect() };
    let flipped_pinned: Vec<bool> = pinned.iter().rev().copied().collect();
    let flipped = forward_reference(
        &weights,
        &flipped_graph,
        &NetInputs {
            grad: &reversed(&grad),
            prev_grad: &reversed(&prev_grad),
            prev_update: &reversed(&prev_update),
            prev_log_scale,
            pinned: &flipped_pinned,
        },
    )
    .expect("reference forward pass on the relabeled graph");
    for i in 0..n {
        let delta = (out.direction[i] - flipped.direction[flip(i)])
            .abs()
            .max_element();
        assert!(
            delta < 1.0e-9,
            "vertex {i}: direction changed by {delta:e} under relabeling"
        );
    }
    for axis in 0..3 {
        assert!((out.increment[axis] - flipped.increment[axis]).abs() < 1.0e-9);
    }
    assert!((out.rms - flipped.rms).abs() <= 1.0e-12 * out.rms.abs());
}

#[test]
fn cloth_net_half_precision_reference_stays_within_tolerance() {
    let (mesh, _rest) = build_garment(4, 3, 2);
    let n = mesh.vertices.len();
    let weights = ClothNetWeights::seeded_random(4);
    let half = weights
        .with_precision(ClothNetPrecision::F16)
        .expect("half-precision copy");
    assert_eq!(half.precision(), ClothNetPrecision::F16);
    let graph = NetGraph::from_mesh(&mesh).expect("fixture graph");
    let pinned: Vec<bool> = mesh.vertices.iter().map(|v| v.pin).collect();
    let grad = widen(&seeded_vectors(21, n, 3.0));
    let prev_grad = widen(&seeded_vectors(22, n, 3.0));
    let prev_update = widen(&seeded_vectors(23, n, 2.0e-3));
    let inputs = NetInputs {
        grad: &grad,
        prev_grad: &prev_grad,
        prev_update: &prev_update,
        prev_log_scale: [-6.9, -6.0, -5.0],
        pinned: &pinned,
    };
    let full = forward_reference(&weights, &graph, &inputs).expect("f32 reference");
    let quantized = forward_reference(&half, &graph, &inputs).expect("f16 reference");
    let mut worst = 0.0_f64;
    for (a, b) in full.direction.iter().zip(&quantized.direction) {
        worst = worst.max((*a - *b).abs().max_element());
    }
    for axis in 0..3 {
        worst = worst.max((full.increment[axis] - quantized.increment[axis]).abs());
    }
    assert!(
        worst > 0.0,
        "half precision changed nothing: the quantized path did not run"
    );
    assert!(worst < 5.0e-3, "half precision moved an output by {worst:e}");
}

#[test]
fn cloth_net_shaders_stay_inside_limits() {
    assert_eq!(NET_SHADERS.len(), 8);
    let wg_tag = format!("@workgroup_size({WORKGROUP_SIZE}, 1, 1)");
    for &(name, src) in NET_SHADERS {
        let code: String = src
            .lines()
            .map(|l| l.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(code.contains("@compute"), "{name}: missing @compute entry point");
        assert_eq!(
            code.matches("@compute").count(),
            code.matches(&wg_tag).count(),
            "{name}: every entry point must declare {wg_tag} (spec 55 § 11.9)"
        );
        let storage_bindings = code.matches("var<storage").count();
        assert!(
            (1..=MAX_STORAGE_BUFFERS_PER_STAGE).contains(&storage_bindings),
            "{name}: {storage_bindings} storage buffers, the limit is {MAX_STORAGE_BUFFERS_PER_STAGE}"
        );
        for forbidden in [
            "var<workgroup>",
            "var<private>",
            "atomic<f32>",
            "atomic<f16>",
            "atomic<i64>",
            "atomic<u64>",
            "enable f16",
            "isnan(",
            "isinf(",
            "erf(",
        ] {
            assert!(!code.contains(forbidden), "{name}: contains `{forbidden}`");
        }

        // Only the three matmul shaders have a half-precision variant, and it is the same text
        // with the extension switched on.
        let variant = f16_shader_variant(src);
        assert_eq!(variant.is_some(), NET_F16_SHADERS.contains(&name), "{name}");
        if let Some(text) = variant {
            assert!(
                text.starts_with("enable f16;"),
                "{name}: variant does not enable f16"
            );
            assert!(
                text.contains("array<f16>"),
                "{name}: variant stores no f16 weights"
            );
        }
    }
}

#[test]
fn cloth_solver_replays_on_one_device() {
    // The CPU reference is one device: two fresh 300-step runs must agree bit for bit.
    let (mesh, rest) = build_garment(3, 3, 1);
    replay_scenario(&rest, 300, || CpuGarment::new(&mesh, &rest, 5));
}

#[test]
fn cloth_guard_catches_nan_and_impulse() {
    let (mesh, rest) = build_garment(3, 3, 1);
    guard_scenario(&mesh, &rest, || CpuGarment::new(&mesh, &rest, 5));
}

#[test]
fn cloth_solver_respects_pins_reach_and_standoff() {
    let (mesh, rest) = build_garment(3, 3, 1);
    let n = rest.len();
    let reach = 0.003_f32;
    let mut garment = CpuGarment::new(&mesh, &rest, 5);
    let constraints = vec![
        LearnedVertexConstraint {
            reach: Some(reach),
            standoff: Some(0.0),
            normal: Vec3::Z,
        };
        n
    ];
    garment
        .0
        .set_constraints(&constraints)
        .expect("constraints are valid");
    let short = vec![LearnedVertexConstraint::default(); n - 1];
    assert_eq!(
        garment.0.set_constraints(&short).map_err(|e| e.code()),
        Err("cloth_gpu_state_mismatch")
    );

    for step in 0..20 {
        let targets = targets_at(&rest, step);
        garment.step(&targets, &wind_at(n, step));
        let snapshot = garment.snapshot();
        assert_eq!(snapshot.stats.last_fault, None, "step {step}");
        for (i, vertex) in mesh.vertices.iter().enumerate() {
            let offset = Vec3::from_array(snapshot.positions[i]) - targets[i];
            if vertex.pin {
                assert_eq!(
                    offset,
                    Vec3::ZERO,
                    "step {step}: pinned vertex {i} left its target"
                );
                assert_eq!(
                    snapshot.velocities[i], [0.0; 3],
                    "step {step}: pinned vertex {i} has a velocity"
                );
            } else {
                assert!(
                    offset.length() <= reach + 1.0e-5,
                    "step {step}: vertex {i} is {} m from its target, past its reach",
                    offset.length()
                );
                assert!(
                    offset.z >= -1.0e-5,
                    "step {step}: vertex {i} sank {} m below its pose",
                    -offset.z
                );
            }
        }
    }

    // A wrong slice length or a non-finite pose is an input error, not a guard trip.
    let stats_before = garment.snapshot().stats;
    let mut bad_targets = targets_at(&rest, 0);
    bad_targets[0].x = f32::NAN;
    let wind = wind_at(n, 0);
    assert_eq!(
        garment.0.step(&bad_targets, &wind).map_err(|e| e.code()),
        Err("cloth_solver_invalid")
    );
    assert_eq!(
        garment.0.step(&bad_targets[1..], &wind).map_err(|e| e.code()),
        Err("cloth_gpu_state_mismatch")
    );
    assert_eq!(garment.snapshot().stats, stats_before);
}

#[cfg(feature = "cloth-gpu")]
mod gpu_tests {
    use super::*;
    use regia_physics::cloth::learned::gpu_energy::GpuEnergyEvaluator;
    use regia_physics::cloth::learned::net::GpuNetParams;
    use regia_physics::cloth::learned::net::gpu::GpuNet;
    use regia_physics::cloth::learned::solver::gpu::GpuLearnedSolver;
    use std::sync::OnceLock;

    struct HeadlessGpu {
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter_name: String,
        backend: wgpu::Backend,
    }

    fn adapter() -> &'static wgpu::Adapter {
        static ADAPTER: OnceLock<wgpu::Adapter> = OnceLock::new();
        ADAPTER.get_or_init(|| {
            let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
            desc.backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::PRIMARY);
            let instance = wgpu::Instance::new(desc);
            regia_core::tasks::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: None,
                force_fallback_adapter: false,
                ..Default::default()
            }))
            .or_else(|_| {
                regia_core::tasks::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    compatible_surface: None,
                    force_fallback_adapter: true,
                    ..Default::default()
                }))
            })
            .expect("headless wgpu adapter (lavapipe or hardware GPU)")
        })
    }

    fn open_device(label: &str, features: wgpu::Features) -> HeadlessGpu {
        let adapter = adapter();
        let info = adapter.get_info();
        let (device, queue) = regia_core::tasks::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some(label),
            required_features: features,
            required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
            ..Default::default()
        }))
        .expect("wgpu device");
        HeadlessGpu {
            device,
            queue,
            adapter_name: info.name,
            backend: info.backend,
        }
    }

    /// The device every `f32` test shares.
    fn shared_gpu() -> &'static HeadlessGpu {
        static GPU: OnceLock<HeadlessGpu> = OnceLock::new();
        GPU.get_or_init(|| open_device("cloth_learned_net_test", wgpu::Features::empty()))
    }

    /// A device with half-precision shader support, when the adapter has it.
    fn half_gpu() -> Option<&'static HeadlessGpu> {
        static GPU: OnceLock<Option<HeadlessGpu>> = OnceLock::new();
        GPU.get_or_init(|| {
            adapter()
                .features()
                .contains(wgpu::Features::SHADER_F16)
                .then(|| open_device("cloth_learned_net_test_f16", wgpu::Features::SHADER_F16))
        })
        .as_ref()
    }

    struct GpuGarment {
        gpu: &'static HeadlessGpu,
        solver: GpuLearnedSolver,
    }

    impl GpuGarment {
        fn new(gpu: &'static HeadlessGpu, mesh: &LearnedEnergyMesh, rest: &[Vec3]) -> Self {
            let weights = ClothNetWeights::seeded_random(WEIGHT_SEED);
            let solver = GpuLearnedSolver::new(
                &gpu.device,
                &gpu.queue,
                mesh,
                &weights,
                LearnedSolverParams::default(),
                rest,
            )
            .expect("solver accepts the fixture");
            Self { gpu, solver }
        }
    }

    impl Garment for GpuGarment {
        fn step(&mut self, targets: &[Vec3], wind: &[Vec3]) {
            self.solver
                .step(&self.gpu.device, &self.gpu.queue, targets, wind)
                .expect("substep inputs are valid");
            let _ = self.gpu.device.poll(wgpu::PollType::Poll);
        }

        fn poison(&mut self, vertex: usize) {
            self.solver
                .set_position(&self.gpu.queue, vertex, [f32::NAN, 0.0, 0.0])
                .expect("vertex is in range");
        }

        fn kick(&mut self, vertex: usize, impulse: Vec3) {
            self.solver
                .apply_impulse(vertex, impulse)
                .expect("vertex is in range");
        }

        fn snapshot(&self) -> Snapshot {
            let read = self
                .solver
                .read_snapshot(&self.gpu.device, &self.gpu.queue)
                .expect("solver state reads back");
            let digest = read.replay_digest();
            let snapshot = Snapshot {
                positions: read.positions,
                velocities: read.velocities,
                stats: read.stats,
            };
            assert_eq!(snapshot.digest(), digest);
            snapshot
        }
    }

    /// Runs the forward pass on `gpu` and on the CPU reference for three gradient magnitudes and
    /// returns the largest difference of any output.
    fn net_parity(gpu: &HeadlessGpu, weights: &ClothNetWeights, expect_half: bool) -> f64 {
        let (mesh, _rest) = build_garment(4, 4, 2);
        let n = mesh.vertices.len();
        let pinned: Vec<bool> = mesh.vertices.iter().map(|v| v.pin).collect();
        let free = pinned.iter().filter(|p| !**p).count();
        assert!(free < n && free > 0, "the fixture needs pinned and free vertices");

        let evaluator = GpuEnergyEvaluator::new(&gpu.device, &mesh).expect("energy buffers");
        let buffers = evaluator.buffers();
        let graph = NetGraph::from_mesh(&mesh).expect("fixture graph");
        let net = GpuNet::new(
            &gpu.device,
            weights,
            &graph,
            &buffers.grad_out,
            &buffers.vertex_static,
        )
        .expect("network pipelines");
        assert_eq!(net.uses_half_precision(), expect_half);
        let cap = LearnedSolverParams::default().log_scale_cap();
        net.write_params(
            &gpu.queue,
            &GpuNetParams::for_forward(n as u32, free as u32, weights.meta(), cap),
        );

        let mut worst = 0.0_f64;
        for (case, magnitude) in [1.0e-3_f32, 1.0, 1.0e4].into_iter().enumerate() {
            let seed = 100 + case as u64 * 10;
            let grad = seeded_vectors(seed, n, magnitude);
            let prev_grad = seeded_vectors(seed + 1, n, magnitude * 0.5);
            let prev_update = seeded_vectors(seed + 2, n, 2.0e-3);
            let prev_log_scale = [-6.9_f32, -6.0, -5.2];
            let rows: Vec<[f32; 4]> = grad.iter().map(|g| [g[0], g[1], g[2], 0.0]).collect();
            gpu.queue
                .write_buffer(&buffers.grad_out, 0, &bytemuck_bytes(&rows));
            net.write_history(&gpu.queue, &prev_grad, &prev_update, prev_log_scale)
                .expect("history has one row per vertex");
            let out = net
                .evaluate(&gpu.device, &gpu.queue)
                .expect("forward pass reads back");

            let reference = forward_reference(
                weights,
                &graph,
                &NetInputs {
                    grad: &widen(&grad),
                    prev_grad: &widen(&prev_grad),
                    prev_update: &widen(&prev_update),
                    prev_log_scale: prev_log_scale.map(f64::from),
                    pinned: &pinned,
                },
            )
            .expect("reference forward pass");
            assert!(!reference.non_finite);
            assert_eq!(
                out.flags & FLAG_NON_FINITE,
                0,
                "case {case}: GPU raised the non-finite flag"
            );
            assert_eq!(out.direction.len(), n);
            for (i, (gpu_dir, cpu_dir)) in out.direction.iter().zip(&reference.direction).enumerate() {
                let delta = (Vec3::from_array(*gpu_dir).as_dvec3() - *cpu_dir)
                    .abs()
                    .max_element();
                assert!(
                    delta.is_finite(),
                    "case {case}: vertex {i} direction is not finite"
                );
                worst = worst.max(delta);
            }
            for (axis, previous) in prev_log_scale.into_iter().enumerate() {
                worst = worst.max((f64::from(out.increment[axis]) - reference.increment[axis]).abs());
                let scale = (f64::from(previous) + reference.increment[axis]).clamp(-20.0, f64::from(cap));
                worst = worst.max((f64::from(out.log_scale[axis]) - scale).abs());
            }
            worst = worst.max(((f64::from(out.rms) - reference.rms) / reference.rms).abs());
            worst = worst.max(((f64::from(out.residual) - reference.residual) / reference.residual).abs());
        }
        worst
    }

    /// Bytes of `vec4<f32>` rows, written out by hand so the test needs no extra dependency.
    fn bytemuck_bytes(rows: &[[f32; 4]]) -> Vec<u8> {
        rows.iter().flatten().flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn cloth_net_gpu_matches_cpu() {
        let gpu = shared_gpu();
        let weights = ClothNetWeights::seeded_random(5);
        let worst = net_parity(gpu, &weights, false);
        eprintln!(
            "cloth_net_gpu_matches_cpu: f32 worst difference {worst:.3e} on {} ({:?})",
            gpu.adapter_name, gpu.backend
        );
        assert!(
            worst < 1.0e-4,
            "f32 forward pass differs from the reference by {worst:e}"
        );

        let Some(half) = half_gpu() else {
            eprintln!(
                "cloth_net_gpu_matches_cpu: {} has no shader f16 support, half-precision path not run",
                gpu.adapter_name
            );
            return;
        };
        let half_weights = weights
            .with_precision(ClothNetPrecision::F16)
            .expect("half-precision copy");
        let worst = net_parity(half, &half_weights, true);
        eprintln!(
            "cloth_net_gpu_matches_cpu: f16 worst difference {worst:.3e} on {} ({:?})",
            half.adapter_name, half.backend
        );
        assert!(
            worst < 5.0e-3,
            "f16 forward pass differs from the reference by {worst:e}"
        );
    }

    #[test]
    fn cloth_solver_replays_on_one_device() {
        let gpu = shared_gpu();
        let (mesh, rest) = build_garment(4, 4, 2);
        replay_scenario(&rest, 300, || GpuGarment::new(gpu, &mesh, &rest));
    }

    #[test]
    fn cloth_guard_catches_nan_and_impulse() {
        let gpu = shared_gpu();
        let (mesh, rest) = build_garment(4, 4, 2);
        guard_scenario(&mesh, &rest, || GpuGarment::new(gpu, &mesh, &rest));
    }

    #[test]
    fn cloth_solver_gpu_tracks_the_cpu_reference_for_one_substep() {
        // One substep from rest: the f32 GPU loop and the f64 reference see the same inputs, so
        // their positions may only differ by accumulated rounding.
        let gpu = shared_gpu();
        let (mesh, rest) = build_garment(3, 3, 1);
        let n = rest.len();
        let mut on_gpu = GpuGarment::new(gpu, &mesh, &rest);
        let mut on_cpu = CpuGarment::new(&mesh, &rest, LearnedSolverParams::default().iterations);
        let targets = targets_at(&rest, 0);
        let wind = wind_at(n, 0);
        on_gpu.step(&targets, &wind);
        on_cpu.step(&targets, &wind);
        let a = on_gpu.snapshot();
        let b = on_cpu.snapshot();
        assert_eq!(a.stats.last_fault, None);
        assert_eq!(b.stats.last_fault, None);
        assert_eq!(a.stats.iterations, b.stats.iterations);
        let mut worst = 0.0_f32;
        for (p, q) in a.positions.iter().zip(&b.positions) {
            worst = worst.max((Vec3::from_array(*p) - Vec3::from_array(*q)).abs().max_element());
        }
        eprintln!(
            "cloth_solver_gpu_tracks_the_cpu_reference_for_one_substep: worst position gap {worst:.3e} m"
        );
        assert!(
            worst < 1.0e-4,
            "GPU and reference positions differ by {worst:e} m after one substep"
        );
    }

    #[test]
    fn cloth_solver_gpu_attachments_and_state_track_the_cpu_reference() {
        // Slack and dampers on every attachment and a state written from the CPU: the damper needs
        // the targets of the substep before, so the second substep is the one that shows it.
        let gpu = shared_gpu();
        let (mesh, rest) = build_garment(3, 3, 1);
        let n = rest.len();
        let mut on_gpu = GpuGarment::new(gpu, &mesh, &rest);
        let mut on_cpu = CpuGarment::new(&mesh, &rest, LearnedSolverParams::default().iterations);
        let attachments = vec![
            LearnedAttachment {
                slack: 0.002,
                damping: 0.02,
            };
            n
        ];
        on_gpu
            .solver
            .set_attachments(&gpu.queue, &attachments)
            .expect("attachments are valid");
        on_cpu
            .0
            .set_attachments(&attachments)
            .expect("attachments are valid");
        let moved: Vec<Vec3> = rest.iter().map(|p| *p + Vec3::new(0.0, 0.0, 0.003)).collect();
        let drift = vec![Vec3::new(0.05, 0.0, 0.0); n];
        on_gpu
            .solver
            .set_state(&gpu.queue, &moved, &drift)
            .expect("state is valid");
        on_cpu.0.set_state(&moved, &drift).expect("state is valid");
        for step in 0..2 {
            let targets = targets_at(&rest, step * 20);
            let wind = wind_at(n, step);
            on_gpu.step(&targets, &wind);
            on_cpu.step(&targets, &wind);
        }
        let a = on_gpu.snapshot();
        let b = on_cpu.snapshot();
        assert_eq!(a.stats.last_fault, None);
        assert_eq!(b.stats.last_fault, None);
        let worst = a
            .positions
            .iter()
            .zip(&b.positions)
            .map(|(p, q)| (Vec3::from_array(*p) - Vec3::from_array(*q)).abs().max_element())
            .fold(0.0_f32, f32::max);
        eprintln!(
            "cloth_solver_gpu_attachments_and_state_track_the_cpu_reference: worst position gap {worst:.3e} m"
        );
        assert!(
            worst < 1.0e-4,
            "GPU and reference positions differ by {worst:e} m after two substeps"
        );
    }

    #[test]
    fn cloth_solver_gpu_late_readback_is_the_state_it_was_asked_for() {
        let gpu = shared_gpu();
        let (mesh, rest) = build_garment(3, 3, 1);
        let mut garment = GpuGarment::new(gpu, &mesh, &rest);
        let poll = |garment: &mut GpuGarment| {
            garment
                .solver
                .poll_snapshot(&gpu.device)
                .expect("the copy arrives")
        };
        assert!(poll(&mut garment).is_none(), "nothing was asked for");

        garment.step(&targets_at(&rest, 0), &wind_at(rest.len(), 0));
        let asked = garment
            .solver
            .read_snapshot(&gpu.device, &gpu.queue)
            .expect("solver state reads back");
        garment.solver.request_snapshot(&gpu.device, &gpu.queue);
        // A later substep and a second request change nothing about the copy in flight.
        garment.step(&targets_at(&rest, 1), &wind_at(rest.len(), 1));
        garment.solver.request_snapshot(&gpu.device, &gpu.queue);
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("device poll");
        let (late, _) = poll(&mut garment).expect("the copy is there after the wait");
        assert_eq!(late.positions, asked.positions);
        assert_eq!(late.velocities, asked.velocities);
        assert_eq!(late.stats.steps, 1);
        assert!(poll(&mut garment).is_none(), "one request gives one state");

        // Writing the state drops a copy of the old one.
        garment.solver.request_snapshot(&gpu.device, &gpu.queue);
        let still = vec![Vec3::ZERO; rest.len()];
        garment
            .solver
            .set_state(&gpu.queue, &rest, &still)
            .expect("state is valid");
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("device poll");
        assert!(poll(&mut garment).is_none(), "the old state was dropped");
    }
}
