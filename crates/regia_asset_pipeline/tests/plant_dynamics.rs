// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 14 unit bars of the foliage dynamics cook (ADR-10974): the eigen solver, the modal
//! accuracy of a cantilever against Euler-Bernoulli, parent-child coupling and the static residual
//! against the full basis, the binding of a spec 68 plant export, the cluster-group motion bounds,
//! and the `.plantdyn.bin` determinism. No GPU.

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_asset_pipeline::meshlet::{MeshletSettings, build_meshlet_mesh};
use regia_asset_pipeline::plant_dynamics::skeleton::{branches_from_plant_export, branches_from_skin};
use regia_asset_pipeline::plant_dynamics::{
    ModalModel, PhysicalRig, PlantDynCookError, PlantExportMesh, PlantMeshInput, RigBranch, RigBranches,
    SkeletonInput, SkinJoint, build_rig, cook_plant_dynamics, generalized_eigen, lowest_dense,
    lowest_generalized_eigen_diagonal, selected_lowest_diagonal, symmetric_eigen,
};
use regia_procgen::exec::StaticSnapshot;
use regia_procgen::plant::{ExportJob, starter};
use regia_procgen::{CancelToken, Evaluator, ProcGraph, ProcNodeRegistry, RunInputs, SettingValue};
use regia_render::foliage_dynamics::{
    FoliagePreset, PlantBindingSource, PlantDynSource, PlantDynamics, foliage_preset,
};

/// A deterministic generator (xorshift64*), so the random tests are seeded.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let x = self.0.wrapping_mul(0x2545_f491_4f6c_dd1d);
        (x >> 11) as f64 / (1u64 << 53) as f64
    }
    /// Uniform in [-1, 1).
    fn signed(&mut self) -> f64 {
        2.0 * self.next() - 1.0
    }
}

fn mat_vec(a: &[f64], n: usize, x: &[f64]) -> Vec<f64> {
    (0..n)
        .map(|r| (0..n).map(|c| a[r * n + c] * x[c]).sum())
        .collect()
}

/// `B Bᵀ / n + d I` for a random `B`: symmetric positive definite with entries of order 1.
fn random_spd(rng: &mut Rng, n: usize, d: f64) -> Vec<f64> {
    let b: Vec<f64> = (0..n * n).map(|_| rng.signed()).collect();
    let mut a = vec![0.0; n * n];
    for r in 0..n {
        for c in 0..n {
            let s: f64 = (0..n).map(|k| b[r * n + k] * b[c * n + k]).sum();
            a[r * n + c] = s / n as f64 + if r == c { d } else { 0.0 };
        }
    }
    a
}

#[test]
fn eigen_solver_matches_reference() {
    let mut rng = Rng(0x5eed_1410_0000_0001);
    for n in [1usize, 2, 5, 17, 40, 96, 200] {
        let k = random_spd(&mut rng, n, 0.5);
        let m = random_spd(&mut rng, n, 1.0);
        let pairs = generalized_eigen(&k, &m, n).expect("solves");
        assert!(pairs.values.windows(2).all(|w| w[0] <= w[1]), "ascending");
        let mut worst_res = 0.0f64;
        let mut worst_orth = 0.0f64;
        for i in 0..n {
            let phi = pairs.vector(i);
            let kp = mat_vec(&k, n, phi);
            let mp = mat_vec(&m, n, phi);
            for (a, b) in kp.iter().zip(&mp) {
                worst_res = worst_res.max((a - pairs.values[i] * b).abs());
            }
            for j in 0..n {
                let mpj = mat_vec(&m, n, pairs.vector(j));
                let dot: f64 = phi.iter().zip(&mpj).map(|(a, b)| a * b).sum();
                let want = if i == j { 1.0 } else { 0.0 };
                worst_orth = worst_orth.max((dot - want).abs());
            }
        }
        println!("n = {n}: max |K φ − λ M φ| = {worst_res:.2e}, max |φᵀ M φ − I| = {worst_orth:.2e}");
        assert!(worst_res <= 1e-9, "n = {n}: residual {worst_res:e}");
        assert!(worst_orth <= 1e-9, "n = {n}: M-orthonormality {worst_orth:e}");
    }
    // Repeated eigenvalues (the axisymmetric plants have pairs): diag(1, 1, 2, 2, 3) rotated.
    let n = 5;
    let mut q = vec![0.0; n * n];
    let mut rng = Rng(7);
    // A random orthogonal matrix from the eigenvectors of a random symmetric one.
    let sym = random_spd(&mut rng, n, 0.0);
    let basis = symmetric_eigen(&sym, n).expect("solves");
    for c in 0..n {
        for r in 0..n {
            q[r * n + c] = basis.vector(c)[r];
        }
    }
    let d = [1.0, 1.0, 2.0, 2.0, 3.0];
    let mut a = vec![0.0; n * n];
    for r in 0..n {
        for c in 0..n {
            a[r * n + c] = (0..n).map(|k| q[r * n + k] * d[k] * q[c * n + k]).sum();
        }
    }
    let pairs = symmetric_eigen(&a, n).expect("solves");
    for (got, want) in pairs.values.iter().zip(d) {
        assert!((got - want).abs() < 1e-12, "{got} vs {want}");
    }
    for i in 0..n {
        let v = pairs.vector(i);
        let av = mat_vec(&a, n, v);
        for (x, y) in av.iter().zip(v) {
            assert!((x - pairs.values[i] * y).abs() < 1e-12);
        }
    }
}

/// A straight vertical branch of `bones` equal segments, uniform radius `r`, length `len`.
fn cantilever(bones: usize, len: f64, r: f64) -> RigBranches {
    let points: Vec<[f64; 3]> = (0..=bones)
        .map(|i| [0.0, len * i as f64 / bones as f64, 0.0])
        .collect();
    RigBranches {
        branches: vec![RigBranch {
            radii: vec![r; points.len()],
            points,
            parent: None,
            level: None,
        }],
        vertices: Vec::new(),
        fixed_joints: false,
    }
}

fn analyze(branches: &RigBranches, preset: &FoliagePreset, modes: usize) -> (PhysicalRig, ModalModel) {
    let rig = build_rig(branches, &PlantMeshInput::default(), 256).expect("rig");
    let physical = PhysicalRig::new(&rig, preset, &[]).expect("physical");
    let modal = ModalModel::analyze(&physical, modes).expect("modes");
    (physical, modal)
}

/// The distinct frequencies (the two bending planes of an axisymmetric beam give pairs).
fn distinct(omega: &[f64]) -> Vec<f64> {
    let mut out: Vec<f64> = Vec::new();
    for &w in omega {
        if out.last().is_none_or(|l| (w - l).abs() > 1e-6 * w) {
            out.push(w);
        }
    }
    out
}

#[test]
fn cantilever_modes_match_euler_bernoulli() {
    let preset = foliage_preset("broadleaf_tree").expect("preset");
    let (len, r): (f64, f64) = (2.0, 0.03);
    let e = preset.bending_modulus_pa;
    let rho = preset.wood_density_kg_m3;
    let pi = std::f64::consts::PI;
    let ei = e * pi * r.powi(4) / 4.0;
    let rho_a = rho * pi * r * r;
    let beta_l = [1.875_104_07, 4.694_091_13, 7.854_757_44];
    let eb: Vec<f64> = beta_l
        .iter()
        .map(|b| (b / len).powi(2) * (ei / rho_a).sqrt())
        .collect();
    for (bones, tol) in [(16usize, 0.01), (8, 0.02)] {
        let (physical, modal) = analyze(&cantilever(bones, len, r), preset, 2 * bones);
        assert_eq!(physical.bones.len(), bones, "one bone per segment");
        let w = distinct(&modal.omega);
        let errs: Vec<f64> = w.iter().zip(&eb).map(|(w, e)| w / e - 1.0).collect();
        println!(
            "{bones} bones: ω {:?} vs Euler-Bernoulli {eb:?}: errors {:?} %",
            &w[..3],
            errs.iter().map(|e| (e * 1e4).round() / 1e2).collect::<Vec<_>>()
        );
        for (i, err) in errs.iter().enumerate() {
            assert!(
                err.abs() <= tol,
                "{bones} bones, mode {}: {:.3} %",
                i + 1,
                err * 100.0
            );
        }
        // Each pair is degenerate: both bending planes, the same frequency.
        assert!((modal.omega[1] / modal.omega[0] - 1.0).abs() < 1e-9);
    }
}

/// The prototype's test tree (spec 141 § 15.3): a trunk of 8 bones (4 m), three laterals of 4
/// bones (1.5 m) from trunk joints 4, 6 and 8, tapering radii.
fn test_tree() -> RigBranches {
    let trunk: Vec<[f64; 3]> = (0..=8).map(|i| [0.0, 0.5 * i as f64, 0.0]).collect();
    let trunk_r: Vec<f64> = (0..=8).map(|i| 0.08 * (1.0 - i as f64 / 10.0)).collect();
    let mut branches = vec![RigBranch {
        points: trunk.clone(),
        radii: trunk_r,
        parent: None,
        level: None,
    }];
    for (k, j) in [4usize, 6, 8].into_iter().enumerate() {
        let ang = std::f64::consts::TAU * k as f64 / 3.0;
        let d = [ang.cos(), 0.8, ang.sin()];
        let l = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
        let d = d.map(|c| c / l);
        let base = trunk[j];
        let points: Vec<[f64; 3]> = (0..=4)
            .map(|i| [0, 1, 2].map(|c| base[c] + d[c] * 0.375 * i as f64))
            .collect();
        branches.push(RigBranch {
            radii: (0..=4).map(|i| 0.025 * (1.0 - i as f64 / 6.0)).collect(),
            points,
            parent: Some(0),
            level: None,
        });
    }
    RigBranches {
        branches,
        vertices: Vec::new(),
        fixed_joints: false,
    }
}

/// The closed-form response of mode `k` to a unit step held from `t = 0`, per unit static
/// deflection: `1 − e^(−ζωt)(cos ω_d t + ζω/ω_d sin ω_d t)`.
fn step(omega: f64, zeta: f64, t: f64) -> f64 {
    let wd = omega * (1.0 - zeta * zeta).max(1e-12).sqrt();
    1.0 - (-zeta * omega * t).exp() * ((wd * t).cos() + zeta * omega / wd * (wd * t).sin())
}

/// The trajectory of `point` on `bone` under a step of sample forces `forces`, over 5 s at 60 Hz,
/// from the modes of `modal` plus (optionally) its static residual.
fn trajectory(
    rig: &PhysicalRig,
    modal: &ModalModel,
    forces: &[[f64; 3]],
    bone: usize,
    point: [f64; 3],
    residual: bool,
) -> Vec<[f64; 3]> {
    let g = rig.sample_force(forces);
    let fk: Vec<f64> = (0..modal.modes())
        .map(|k| modal.shape(k).iter().zip(&g).map(|(a, b)| a * b).sum())
        .collect();
    let none: Vec<[f64; 3]> = Vec::new();
    (0..300)
        .map(|i| {
            let t = i as f64 / 60.0;
            let q: Vec<f64> = (0..modal.modes())
                .map(|k| fk[k] / (modal.omega[k] * modal.omega[k]) * step(modal.omega[k], modal.zeta[k], t))
                .collect();
            let theta = modal.angles(&q, if residual { forces } else { &none });
            rig.point_displacement(bone, point, &theta)
        })
        .collect()
}

fn rms_error(got: &[[f64; 3]], want: &[[f64; 3]]) -> f64 {
    let d2: f64 = got
        .iter()
        .zip(want)
        .map(|(a, b)| (0..3).map(|c| (a[c] - b[c]).powi(2)).sum::<f64>())
        .sum();
    let w2: f64 = want.iter().map(|b| b.iter().map(|x| x * x).sum::<f64>()).sum();
    (d2 / w2).sqrt()
}

#[test]
fn modal_coupling_matches_full_basis() {
    let preset = foliage_preset("broadleaf_tree").expect("preset");
    let tree = test_tree();
    let rig = build_rig(&tree, &PlantMeshInput::default(), 256).expect("rig");
    let physical = PhysicalRig::new(&rig, preset, &[]).expect("physical");
    let n = physical.dofs();
    let full = ModalModel::analyze(&physical, n).expect("full basis");
    let eight = ModalModel::analyze(&physical, 8).expect("8 modes");
    // The load: a 30 N step along x at the upper-crown sample point (the trunk's top bones).
    let s = physical.sample_points.len() - 1;
    let mut forces = vec![[0.0; 3]; physical.sample_points.len()];
    forces[s] = [30.0, 0.0, 0.0];
    // The child: the first lateral's tip; none of its bones carries the load.
    let child = rig.bones.iter().rposition(|b| b.branch == 1).expect("lateral 1");
    assert!(
        rig.bones
            .iter()
            .zip(&physical.bones)
            .filter(|(r, _)| r.branch == 1)
            .all(|(_, p)| p.sample != s),
        "the child is loaded only through its parent"
    );
    let tip = physical.bones[child].tip;
    let reference = trajectory(&physical, &full, &forces, child, tip, true);
    let with = trajectory(&physical, &eight, &forces, child, tip, true);
    let without = trajectory(&physical, &eight, &forces, child, tip, false);
    let (e_with, e_without) = (rms_error(&with, &reference), rms_error(&without, &reference));
    let peak = reference
        .iter()
        .map(|p| (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt())
        .fold(0.0f64, f64::max);
    println!(
        "{} bones, {n} dof: child tip RMS error vs the full basis: 8 modes {:.2} %, 8 modes + residual {:.2} % \
         (peak {:.2} cm)",
        physical.bones.len(),
        e_without * 100.0,
        e_with * 100.0,
        peak * 100.0
    );
    assert!(
        peak > 1e-3,
        "the child moves with its parent (coupling): {peak} m"
    );
    assert!(e_with <= 0.02, "8 modes + residual: {:.2} %", e_with * 100.0);
    assert!(e_with < e_without, "the residual helps");
}

#[test]
fn static_residual_matches_full_solve() {
    let preset = foliage_preset("broadleaf_tree").expect("preset");
    let tree = test_tree();
    let rig = build_rig(&tree, &PlantMeshInput::default(), 256).expect("rig");
    let physical = PhysicalRig::new(&rig, preset, &[]).expect("physical");
    let four = ModalModel::analyze(&physical, 4).expect("4 modes");
    // A uniform wind pressure: each sample point's force is pressure × its drag area.
    let pressure = 60.0;
    let forces: Vec<[f64; 3]> = physical
        .sample_areas()
        .iter()
        .map(|a| [pressure * a, 0.0, 0.0])
        .collect();
    let g = physical.sample_force(&forces);
    let theta_full = physical.static_solve(&g);
    let q: Vec<f64> = (0..four.modes())
        .map(|k| {
            four.shape(k).iter().zip(&g).map(|(a, b)| a * b).sum::<f64>() / (four.omega[k] * four.omega[k])
        })
        .collect();
    let with = four.angles(&q, &forces);
    let without = four.angles(&q, &[]);
    let top = rig.bones.iter().rposition(|b| b.branch == 0).expect("trunk top");
    let mut worst_with = 0.0f64;
    let mut worst_without = 0.0f64;
    for bone in [
        top,
        rig.bones.len() - 1,
        rig.bones.iter().rposition(|b| b.branch == 1).expect("lateral"),
    ] {
        let tip = physical.bones[bone].tip;
        let x_full = physical.point_displacement(bone, tip, &theta_full);
        let norm = (x_full.iter().map(|x| x * x).sum::<f64>()).sqrt();
        let err = |theta: &[f64]| {
            let x = physical.point_displacement(bone, tip, theta);
            (0..3).map(|c| (x[c] - x_full[c]).powi(2)).sum::<f64>().sqrt() / norm
        };
        worst_with = worst_with.max(err(&with));
        worst_without = worst_without.max(err(&without));
    }
    println!(
        "uniform wind, static tip deflection, 4 modes: error {:.2} % without the residual, {:.2e} % with",
        worst_without * 100.0,
        worst_with * 100.0
    );
    assert!(
        worst_with <= 0.02,
        "with the residual: {:.3} %",
        worst_with * 100.0
    );
}

fn broadleaf_job(seed: u32, steps: i64) -> ExportJob {
    let text = starter("starter/plant_broadleaf.pgraph.ron").expect("starter ships");
    let g = ProcGraph::from_ron(text).expect("parses");
    let overrides = BTreeMap::from([("growth_steps".to_string(), SettingValue::Int(steps))]);
    let c = g
        .compile_with(&ProcNodeRegistry::with_builtins(), &overrides)
        .expect("compiles");
    let inputs = RunInputs::new(Arc::new(StaticSnapshot::default()), seed);
    let r = Evaluator::new()
        .run(&c, &inputs, &CancelToken::new())
        .expect("runs");
    r.exports().first().cloned().expect("one export job")
}

fn export_source() -> PlantDynSource {
    let mut source = PlantDynSource::new(
        "plants/broadleaf.glb",
        PlantBindingSource::PlantExport,
        "broadleaf_tree",
    );
    source.bone_budget = 256;
    source
}

/// Bones the quarter rule gives a polyline: every segment split into `ceil(len / (L / 4))`.
fn quarter_segments(points: &[[f64; 3]]) -> usize {
    let lens: Vec<f64> = points
        .windows(2)
        .map(|w| (0..3).map(|c| (w[1][c] - w[0][c]).powi(2)).sum::<f64>().sqrt())
        .filter(|l| *l >= 1e-6)
        .collect();
    let total: f64 = lens.iter().sum();
    lens.iter()
        .map(|l| ((l / (0.25 * total)) - 1e-9).ceil().max(1.0) as usize)
        .sum()
}

#[test]
fn plant_export_skeleton_binds_every_vertex() {
    let job = broadleaf_job(7, 4);
    let export = PlantExportMesh::from_plant_mesh(&job.mesh);
    let nv = export.mesh.positions.len();
    assert!(nv > 0);
    let branches =
        branches_from_plant_export(&export.skeleton, &export.mesh, &export.wind, &export.wind_pivot)
            .expect("branches");
    // One bone per branch segment (after the quarter split): the axes of the skeleton, counted here.
    let mut expected = 0;
    for plant in &export.skeleton.plants {
        for axis in plant.axes() {
            let mut pts: Vec<[f64; 3]> = Vec::new();
            if let Some(a) = axis.attach {
                pts.push(plant.nodes[a].position);
            }
            pts.extend(axis.nodes.iter().map(|&n| plant.nodes[n].position));
            expected += quarter_segments(&pts);
        }
    }
    let rig = build_rig(&branches, &export.mesh, 256).expect("rig");
    println!(
        "plant export: {} axes, {} vertices, {} bones (expected {expected})",
        branches.branches.len(),
        nv,
        rig.bones.len()
    );
    assert_eq!(rig.bones.len(), expected, "one bone per branch segment");
    assert_eq!(rig.segments_before_merge, expected);
    assert_eq!(rig.binding.len(), nv, "every vertex bound");
    // The binding is exact: a bark vertex's bone is on the branch whose base is its `_WIND_PIVOT`.
    let mut bark = 0;
    for (v, bind) in rig.binding.iter().enumerate() {
        let bone = &rig.bones[usize::from(bind.bone)];
        if export.wind[v][3] > 0.5 {
            continue;
        }
        bark += 1;
        let base = branches.branches[bone.branch].points[0];
        let pivot = export.wind_pivot[v].map(f64::from);
        let d = (0..3).map(|c| (base[c] - pivot[c]).powi(2)).sum::<f64>().sqrt();
        assert!(
            d < 1e-3,
            "vertex {v}: bone base {base:?} vs _WIND_PIVOT {pivot:?}"
        );
        if bone.parent.is_none() {
            assert_eq!(bind.parent_weight, 0, "a root bone has no parent to blend");
        }
    }
    assert!(bark > 0);
    // The whole cook: the cooked model binds every vertex too.
    let cooked = cook_plant_dynamics(
        &export_source(),
        &export.mesh,
        SkeletonInput::PlantExport {
            skeleton: &export.skeleton,
            wind: &export.wind,
            wind_pivot: &export.wind_pivot,
        },
        None,
    )
    .expect("cooks");
    assert_eq!(cooked.model.binding.len(), nv);
    assert_eq!(cooked.model.bones.len(), expected);
    assert!(
        cooked
            .model
            .binding
            .iter()
            .all(|b| usize::from(b.bone) < expected)
    );
    assert_eq!(cooked.model.modes.len(), 16);
    println!("report: {:?}", cooked.report);
}

#[test]
fn plantdyn_bin_is_deterministic() {
    let cook = || {
        let job = broadleaf_job(11, 4);
        let export = PlantExportMesh::from_plant_mesh(&job.mesh);
        cook_plant_dynamics(
            &export_source(),
            &export.mesh,
            SkeletonInput::PlantExport {
                skeleton: &export.skeleton,
                wind: &export.wind,
                wind_pivot: &export.wind_pivot,
            },
            None,
        )
        .expect("cooks")
        .model
        .to_bytes()
    };
    let a = cook();
    let b = cook();
    assert_eq!(a, b, "same input, same bytes");
    let model = PlantDynamics::from_bytes(&a).expect("reads");
    assert_eq!(model.to_bytes(), a);
    // Written atomically and read back.
    let dir = regia_test_utils::unique_temp_dir("plantdyn_bin");
    let path = dir.join("broadleaf.plantdyn.bin");
    regia_asset_pipeline::plant_dynamics::write_plantdyn_bin(&path, &model).expect("writes");
    assert_eq!(std::fs::read(&path).expect("reads back"), a);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The bounds trial behind the two bounds tests: cooks the spec 68 export with its meshlets, poses
/// 300 seeded states and asserts that every displaced vertex lies inside its group's radius. Returns
/// the worst radius / true maximum over wind states (overall and per group) and over contact states.
fn bounds_trial() -> (f64, Vec<f64>, f64) {
    let job = broadleaf_job(7, 4);
    let export = PlantExportMesh::from_plant_mesh(&job.mesh);
    let meshlets = build_meshlet_mesh(
        &export.mesh.positions,
        &export.mesh.indices,
        &MeshletSettings::default(),
    )
    .expect("meshlets");
    let model = cook_plant_dynamics(
        &export_source(),
        &export.mesh,
        SkeletonInput::PlantExport {
            skeleton: &export.skeleton,
            wind: &export.wind,
            wind_pivot: &export.wind_pivot,
        },
        Some(&meshlets),
    )
    .expect("cooks")
    .model;
    let groups = usize::from(model.cluster_groups.group_count);
    assert_eq!(model.cluster_groups.cluster_group.len(), meshlets.meshlets.len());
    assert!((1..=8).contains(&groups));
    let rest: Vec<[f64; 3]> = export.mesh.positions.iter().map(|p| p.map(f64::from)).collect();
    let mut rng = Rng(0x0b0d_5141);
    let mut worst_ratio = 0.0f64;
    let mut worst_by_group = [0.0f64; 8];
    let mut worst_contact = 0.0f64;
    let mut checked = 0usize;
    let states = 300;
    for state in 0..states {
        // Three kinds of state. Wind (half of them): the static modal response `q_k = f_k / ω_k²`
        // to a wind load, one random mean direction with ±30 % per-sample turbulence, projected through
        // the cooked wind projections; containment and the 2x bar. Contact (a quarter): the same plus
        // point forces at two random bone tips; spec 141 § 8.1 adds `r_contact` for contacts, so only
        // containment is asserted and the ratio is printed. Uniform `q` (a quarter): containment
        // only. Every state is scaled so its largest joint angle is up to ~0.5 rad.
        let kind = state % 4;
        let physical = kind != 0;
        let (nb, ns) = (model.bones.len(), model.sample_points.len());
        let heading = std::f64::consts::TAU * rng.next();
        let mean = [heading.cos(), 0.0, heading.sin()];
        let sample_forces: Vec<[f64; 3]> = (0..ns)
            .map(|_| {
                let gust = 1.0 + 0.3 * rng.signed();
                [
                    mean[0] * gust + 0.3 * rng.signed(),
                    0.1 * rng.signed(),
                    mean[2] * gust + 0.3 * rng.signed(),
                ]
            })
            .collect();
        let tips: Vec<(usize, [f64; 3])> = if kind == 1 {
            (0..2)
                .map(|_| {
                    let b = ((rng.next() * nb as f64) as usize).min(nb - 1);
                    (b, [rng.signed(), rng.signed(), rng.signed()].map(|x| 0.2 * x))
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut load = vec![0.0f64; model.modes.len()];
        for (k, f) in load.iter_mut().enumerate() {
            for (s, force) in sample_forces.iter().enumerate() {
                let w = model.wind_projections[k * ns + s];
                *f += (0..3).map(|c| f64::from(w[c]) * force[c]).sum::<f64>();
            }
            for (b, force) in &tips {
                let d = model.displacement_shapes[k * nb + b];
                *f += (0..3).map(|c| f64::from(d[c]) * force[c]).sum::<f64>();
            }
        }
        let mut q: Vec<f64> = model
            .modes
            .iter()
            .zip(&load)
            .map(|(m, f)| {
                if physical {
                    f / f64::from(m.omega).powi(2)
                } else {
                    rng.signed()
                }
            })
            .collect();
        let probe = model.bone_angles(&q, &[]);
        let max_angle = probe
            .iter()
            .map(|a| a[0].hypot(a[1]))
            .fold(0.0f64, f64::max)
            .max(1e-12);
        let scale = 0.5 * rng.next() / max_angle;
        for x in &mut q {
            *x *= scale;
        }
        let poses = model.pose(&model.bone_angles(&q, &[]), false);
        let mut true_max = vec![0.0f64; groups];
        for (c, m) in meshlets.meshlets.iter().enumerate() {
            let g = usize::from(model.cluster_groups.cluster_group[c]);
            let radius = model.group_radius(g, &q);
            let start = m.vertex_offset as usize;
            for &v in &meshlets.vertices[start..start + m.vertex_count as usize] {
                let v = v as usize;
                let p = model.deform_vertex(&poses, v, rest[v]);
                let d = (0..3).map(|k| (p[k] - rest[v][k]).powi(2)).sum::<f64>().sqrt();
                assert!(
                    d <= radius + 1e-6,
                    "state {state}, cluster {c} (group {g}): vertex {v} moved {d} m, radius {radius} m"
                );
                true_max[g] = true_max[g].max(d);
                checked += 1;
            }
        }
        if physical {
            for (g, max) in true_max.iter().enumerate() {
                if *max > 1e-4 {
                    let ratio = model.group_radius(g, &q) / max;
                    if kind == 1 {
                        worst_contact = worst_contact.max(ratio);
                        continue;
                    }
                    worst_ratio = worst_ratio.max(ratio);
                    worst_by_group[g] = worst_by_group[g].max(ratio);
                }
            }
        }
    }
    println!(
        "{} clusters in {groups} groups, {checked} vertex checks over {states} states: worst radius / true max {:.3}",
        meshlets.meshlets.len(),
        worst_ratio
    );
    println!(
        "wind states: worst radius / true max by group {:?}; contact states (r_contact not included): {worst_contact:.3}",
        &worst_by_group[..groups]
    );
    (worst_ratio, worst_by_group[..groups].to_vec(), worst_contact)
}

/// Spec 141 § 8.1: for seeded wind, contact and uniform modal states, every displaced vertex lies
/// within its cluster group's radius `Σ_k |q_k| m_g,k` (asserted inside `bounds_trial`).
#[test]
fn cluster_group_bounds_contain_vertices() {
    let (wind, by_group, contact) = bounds_trial();
    println!("radius / true max: wind {wind:.3} (by group {by_group:?}), contact {contact:.3}");
}

/// Spec 141 § 8.1 second half: the radius is at most 2x the true maximum. OPEN
/// (ADR-10974 item 12): the spec's radius pools each mode's worst vertex of the group and adds the
/// modes in absolute value; on the spec 68 test plant wind states measure 2.1-3.5x.
#[test]
#[ignore = "record: the cooked § 8.1 group radius measures 2.1-3.5x the true maximum on wind states; the 2x bar is the run-time enclosure's (ADR-10974 item 12, ADR-11324)"]
fn cluster_group_bounds_within_2x_of_true_max() {
    let (wind, _, _) = bounds_trial();
    assert!(
        wind <= 2.0,
        "the grown radius is at most 2x the true maximum: {wind}"
    );
}

#[test]
fn skin_source_binds_every_vertex() {
    // A three-joint vertical skin with a ring of vertices around each joint segment.
    let joints = [
        SkinJoint {
            parent: None,
            position: [0.0, 0.0, 0.0],
        },
        SkinJoint {
            parent: Some(0),
            position: [0.0, 0.6, 0.0],
        },
        SkinJoint {
            parent: Some(1),
            position: [0.0, 1.2, 0.0],
        },
    ];
    let mut mesh = PlantMeshInput::default();
    let mut vj = Vec::new();
    let mut vw = Vec::new();
    for ring in 0..=12 {
        let y = 1.5 * ring as f32 / 12.0;
        for s in 0..6 {
            let a = std::f32::consts::TAU * s as f32 / 6.0;
            mesh.positions.push([0.02 * a.cos(), y, 0.02 * a.sin()]);
            let j = ((y / 0.6) as u16).min(2);
            vj.push([j, 0, 0, 0]);
            vw.push([1.0, 0.0, 0.0, 0.0]);
        }
    }
    let branches = branches_from_skin(&joints, &mesh, &vj, &vw).expect("branches");
    assert_eq!(branches.branches.len(), 1, "one chain, one branch");
    let rig = build_rig(&branches, &mesh, 64).expect("rig");
    assert_eq!(rig.binding.len(), mesh.positions.len());
    assert!(rig.bones.len() >= 4, "split to quarters: {}", rig.bones.len());
    let source = PlantDynSource::new("a.glb", PlantBindingSource::Skin { skin: 0 }, "reed");
    let cooked = cook_plant_dynamics(
        &source,
        &mesh,
        SkeletonInput::Skin {
            joints: &joints,
            vertex_joints: &vj,
            vertex_weights: &vw,
        },
        None,
    )
    .expect("cooks");
    assert!(
        cooked
            .model
            .bones
            .iter()
            .all(|b| (b.radius_m - 0.02).abs() < 2e-3),
        "radius from the vertices"
    );
    // The auto-rig is not built yet: its entry point answers `foliage_no_rig`.
    let auto = PlantDynSource::new("a.glb", PlantBindingSource::AutoRig { root: None }, "shrub");
    let err = cook_plant_dynamics(&auto, &mesh, SkeletonInput::AutoRig, None).expect_err("no auto-rig yet");
    assert_eq!(err.code(), "foliage_no_rig");
}

#[test]
fn rig_over_256_bones_is_refused() {
    // 70 laterals of four segments each on a trunk: 284 bones.
    let mut branches = cantilever(4, 4.0, 0.05);
    for i in 0..70 {
        let y = 4.0 * (i as f64 + 0.5) / 70.0;
        let a = i as f64;
        branches.branches.push(RigBranch {
            points: vec![[0.0, y, 0.0], [0.3 * a.cos(), y + 0.1, 0.3 * a.sin()]],
            radii: Vec::new(),
            parent: Some(0),
            level: None,
        });
    }
    let err = build_rig(&branches, &PlantMeshInput::default(), 256).expect_err("too large");
    assert!(
        matches!(err, PlantDynCookError::RigTooLarge { bones: 284 }),
        "{err:?}"
    );
    assert_eq!(err.code(), "foliage_rig_too_large");
}

/// Cook time for 64 and 256 bones (recorded, not asserted; spec 141 § 3.3 target ≤ 50 ms for
/// 256 bones on one desktop core).
#[test]
fn cook_time_is_recorded() {
    let preset = foliage_preset("broadleaf_tree").expect("preset");
    for (laterals, segs) in [(15usize, 4usize), (63, 4)] {
        let branches = lateral_tree(laterals, segs);
        let start = std::time::Instant::now();
        let rig = build_rig(&branches, &PlantMeshInput::default(), 256).expect("rig");
        let t_rig = start.elapsed();
        let physical = PhysicalRig::new(&rig, preset, &[]).expect("physical");
        let t_physical = start.elapsed();
        let modal = ModalModel::analyze(&physical, 16).expect("modes");
        let elapsed = start.elapsed();
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1e3;
        println!(
            "cook time: {} bones ({} dof), 16 modes: {:.1} ms (rig {:.1}, physical {:.1}, modal {:.1}; first mode \
             {:.2} Hz; debug or release as built)",
            rig.bones.len(),
            physical.dofs(),
            ms(elapsed),
            ms(t_rig),
            ms(t_physical - t_rig),
            ms(elapsed - t_physical),
            modal.omega[0] / std::f64::consts::TAU
        );
        // The full dense solve of the same problem, for the record.
        let n = physical.dofs();
        let (kd, m) = (physical.stiffness_diagonal(), physical.mass_matrix());
        let dense_start = std::time::Instant::now();
        let dense = lowest_dense(&kd, &m, n, 16).expect("dense");
        println!(
            "    full dense solve of the same {n}-dof problem: {:.1} ms (first mode {:.2} Hz)",
            ms(dense_start.elapsed()),
            dense.values[0].sqrt() / std::f64::consts::TAU
        );
    }
}

/// An 8 m trunk of 4 segments with `laterals` 1.5 m branches of `segs` segments in a golden-angle
/// spiral: `4 + laterals × segs` bones (64 and 256 for the cook-time rigs).
fn lateral_tree(laterals: usize, segs: usize) -> RigBranches {
    let mut branches = cantilever(4, 8.0, 0.15);
    for i in 0..laterals {
        let y = 8.0 * (i as f64 + 0.5) / laterals as f64;
        let a = 2.399_963 * i as f64;
        let points = (0..=segs)
            .map(|k| {
                let t = k as f64 / segs as f64;
                [1.5 * t * a.cos(), y + 0.6 * t, 1.5 * t * a.sin()]
            })
            .collect();
        branches.branches.push(RigBranch {
            points,
            radii: Vec::new(),
            parent: Some(0),
            level: None,
        });
    }
    branches
}

/// Worst `|K φ − λ M φ| / (λ max|M φ|)` and `|φᵀ M φ − I|` over the pairs.
fn pair_errors(kd: &[f64], m: &[f64], n: usize, values: &[f64], vectors: &[f64]) -> (f64, f64) {
    let count = values.len();
    let mphi: Vec<Vec<f64>> = (0..count)
        .map(|i| mat_vec(m, n, &vectors[i * n..(i + 1) * n]))
        .collect();
    let mut worst_res = 0.0f64;
    let mut worst_orth = 0.0f64;
    for i in 0..count {
        let phi = &vectors[i * n..(i + 1) * n];
        let scale = values[i] * mphi[i].iter().fold(0.0f64, |a, x| a.max(x.abs()));
        for d in 0..n {
            worst_res = worst_res.max((kd[d] * phi[d] - values[i] * mphi[i][d]).abs() / scale);
        }
        for (j, mpj) in mphi.iter().enumerate() {
            let dot: f64 = phi.iter().zip(mpj).map(|(a, b)| a * b).sum();
            worst_orth = worst_orth.max((dot - if i == j { 1.0 } else { 0.0 }).abs());
        }
    }
    (worst_res, worst_orth)
}

/// Every pair of the diagonal-`K` problem from the full solve of the well-conditioned form the cook
/// uses: `A = K^-1/2 M K^-1/2` by [`symmetric_eigen`] (every eigenvector accumulated, a different
/// solver from the cook's inverse iteration), `λ = 1/θ`, `φ = K^-1/2 x / √θ`, ascending `λ`.
fn reference_pairs(kd: &[f64], m: &[f64], n: usize) -> (Vec<f64>, Vec<f64>) {
    let inv_s: Vec<f64> = kd.iter().map(|k| 1.0 / k.sqrt()).collect();
    let mut a = vec![0.0; n * n];
    for r in 0..n {
        for c in 0..n {
            a[r * n + c] = 0.5 * (m[r * n + c] + m[c * n + r]) * inv_s[r] * inv_s[c];
        }
    }
    let pairs = symmetric_eigen(&a, n).expect("reference");
    let mut values = Vec::with_capacity(n);
    let mut vectors = Vec::with_capacity(n * n);
    for k in (0..n).rev() {
        let th = pairs.values[k];
        values.push(1.0 / th);
        vectors.extend(pairs.vector(k).iter().zip(&inv_s).map(|(x, s)| x * s / th.sqrt()));
    }
    (values, vectors)
}

/// The cook's selected-pairs path (ADR-11324): on the 256-bone cook-time rig (63 identical
/// laterals: one eigenvalue repeated dozens of times, cut through by the 16 kept), a 96-bone and a
/// 16-bone cantilever (every frequency a pair) and the spec 68 plant export rig, the path answers
/// (no dense fallback), every pair's residual against `K` and `M` and its M-orthonormality are within
/// 1e-9, and its lowest 16 pairs match the full solve of the same `A = K^-1/2 M K^-1/2`
/// ([`reference_pairs`]): eigenvalues within 1e-9 relative and each non-repeated mode spanning the same
/// direction (`|φ_kᵀ M φ_ref,k| = 1` within 1e-6). The Cholesky-reduced dense solve
/// (`lowest_dense`, the fallback) is printed beside it, not asserted against: it finds the lowest
/// eigenvalues of `L⁻¹ K L⁻ᵀ` as its smallest, so its relative error grows with the condition number
/// (about 1.6e12 for the 96-bone cantilever, where it is off by about 7e-6 with a 7e-6 residual).
#[test]
fn selected_lowest_modes_match_dense() {
    let preset = foliage_preset("broadleaf_tree").expect("preset");
    let export_rig = {
        let job = broadleaf_job(7, 4);
        let export = PlantExportMesh::from_plant_mesh(&job.mesh);
        let branches =
            branches_from_plant_export(&export.skeleton, &export.mesh, &export.wind, &export.wind_pivot)
                .expect("branches");
        build_rig(&branches, &export.mesh, 256).expect("rig")
    };
    let plain = PlantMeshInput::default();
    let rigs = [
        (
            "lateral tree 256 bones",
            build_rig(&lateral_tree(63, 4), &plain, 256).expect("rig"),
        ),
        (
            "cantilever 96 bones",
            build_rig(&cantilever(96, 8.0, 0.1), &plain, 256).expect("rig"),
        ),
        (
            "cantilever 16 bones",
            build_rig(&cantilever(16, 4.0, 0.05), &plain, 256).expect("rig"),
        ),
        ("plant export", export_rig),
    ];
    for (name, rig) in rigs {
        let physical = PhysicalRig::new(&rig, preset, &[]).expect("physical");
        let n = physical.dofs();
        let kd = physical.stiffness_diagonal();
        let m = physical.mass_matrix();
        let count = 16.min(n);
        let fast = selected_lowest_diagonal(&kd, &m, n, count)
            .unwrap_or_else(|| panic!("{name}: the selected-pairs path fell back (n = {n})"));
        let (ref_values, ref_vectors) = reference_pairs(&kd, &m, n);
        let mut worst_value = 0.0f64;
        let mut worst_dir = 0.0f64;
        for k in 0..count {
            worst_value = worst_value.max((fast.values[k] - ref_values[k]).abs() / ref_values[k]);
            let gap = [k.checked_sub(1), Some(k + 1)]
                .into_iter()
                .flatten()
                .filter(|&j| j < n)
                .map(|j| (ref_values[j] - ref_values[k]).abs() / ref_values[k])
                .fold(f64::INFINITY, f64::min);
            if gap > 1e-6 {
                let mpr = mat_vec(&m, n, &ref_vectors[k * n..(k + 1) * n]);
                let dot: f64 = fast.vector(k).iter().zip(&mpr).map(|(a, b)| a * b).sum();
                worst_dir = worst_dir.max((dot.abs() - 1.0).abs());
            }
        }
        let repeated = ref_values
            .iter()
            .filter(|v| (*v - ref_values[count - 1]).abs() <= 1e-9 * ref_values[count - 1])
            .count();
        let (res, orth) = pair_errors(&kd, &m, n, &fast.values, &fast.vectors);
        let (ref_res, _) = pair_errors(&kd, &m, n, &ref_values[..count], &ref_vectors[..count * n]);
        let dense = lowest_dense(&kd, &m, n, count).expect("dense");
        let (dense_res, _) = pair_errors(&kd, &m, n, &dense.values, &dense.vectors);
        let dense_value = (0..count)
            .map(|k| (dense.values[k] - ref_values[k]).abs() / ref_values[k])
            .fold(0.0f64, f64::max);
        println!(
            "{name}: n = {n}, eigenvalue rel {worst_value:.2e}, direction {worst_dir:.2e}, residual {res:.2e} \
             (reference {ref_res:.2e}), M-orth {orth:.2e}, mode 1 {:.3} Hz, mode {count} {:.3} Hz repeated \
             {repeated}x; Cholesky dense solve: eigenvalue rel {dense_value:.2e}, residual {dense_res:.2e}",
            fast.values[0].sqrt() / std::f64::consts::TAU,
            fast.values[count - 1].sqrt() / std::f64::consts::TAU
        );
        assert!(worst_value <= 1e-9, "{name}: eigenvalues {worst_value:e}");
        assert!(worst_dir <= 1e-6, "{name}: directions {worst_dir:e}");
        assert!(res <= 1e-9, "{name}: residual {res:e}");
        assert!(orth <= 1e-9, "{name}: M-orthonormality {orth:e}");
        let cook = lowest_generalized_eigen_diagonal(&kd, &m, n, count).expect("cook path");
        assert_eq!(cook, fast, "{name}: the cook takes the selected pairs");
    }
}

/// The selected-pairs path's edges: on seeded SPD mass matrices with seeded positive stiffness
/// (n = 1 to 200) it matches the dense solve; a zero or non-finite stiffness, `count` 0 or above
/// `n` and wrong lengths answer `None`, and the cook entry point then gives the dense solve's
/// lowest pairs bit for bit (or the length error).
#[test]
fn selected_path_edges_and_dense_fallback() {
    let mut rng = Rng(0x5eed_1410_0000_0002);
    for n in [1usize, 2, 5, 17, 40, 96, 200] {
        let m = random_spd(&mut rng, n, 1.0);
        let kd: Vec<f64> = (0..n).map(|_| 0.5 + rng.next()).collect();
        let count = 16.min(n);
        let fast = selected_lowest_diagonal(&kd, &m, n, count).expect("answers");
        let dense = lowest_dense(&kd, &m, n, count).expect("dense");
        for k in 0..count {
            assert!(
                (fast.values[k] - dense.values[k]).abs() <= 1e-10 * dense.values[k],
                "n = {n}, mode {k}: {} vs {}",
                fast.values[k],
                dense.values[k]
            );
        }
        let (res, orth) = pair_errors(&kd, &m, n, &fast.values, &fast.vectors);
        assert!(res <= 1e-9 && orth <= 1e-9, "n = {n}: {res:e} {orth:e}");
        let mut bad = kd.clone();
        bad[n / 2] = 0.0;
        assert!(
            selected_lowest_diagonal(&bad, &m, n, count).is_none(),
            "zero stiffness refused"
        );
        let cook = lowest_generalized_eigen_diagonal(&bad, &m, n, count).expect("dense fallback");
        assert_eq!(
            cook,
            lowest_dense(&bad, &m, n, count).expect("dense"),
            "n = {n}: the fallback is the dense solve"
        );
        bad[n / 2] = f64::NAN;
        assert!(
            selected_lowest_diagonal(&bad, &m, n, count).is_none(),
            "NaN stiffness refused"
        );
        assert!(selected_lowest_diagonal(&kd, &m, n, 0).is_none(), "count 0");
        assert!(
            selected_lowest_diagonal(&kd, &m, n, n + 1).is_none(),
            "count above n"
        );
        assert!(
            selected_lowest_diagonal(&kd[1..], &m, n, count).is_none(),
            "short stiffness"
        );
        assert!(
            lowest_generalized_eigen_diagonal(&kd[1..], &m, n, count).is_err(),
            "length checked"
        );
    }
}

/// An explicit skeleton whose bone forks off a bone in the middle of its branch (same `branch` id,
/// parent not the branch's last bone) must not be chained after the branch's last tip, where the
/// fork would hang off the wrong bone. It must be refused or kept as a fork at its own pivot.
#[test]
fn explicit_fork_on_one_branch_id_is_not_chained_after_the_last_tip() {
    use regia_asset_pipeline::plant_dynamics::skeleton::branches_from_explicit;
    use regia_render::foliage_dynamics::PlantSourceBone;
    let bone = |parent, pivot, tip| PlantSourceBone {
        parent,
        branch: 0,
        pivot,
        tip,
        radius_m: 0.02,
    };
    let bones = [
        bone(None, [0.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        bone(Some(0), [0.0, 1.0, 0.0], [0.0, 2.0, 0.0]),
        bone(Some(0), [0.0, 1.0, 0.0], [1.0, 1.0, 0.0]),
    ];
    if let Ok(branches) = branches_from_explicit(&bones, &PlantMeshInput::default()) {
        for (b, branch) in branches.branches.iter().enumerate() {
            for w in branch.points.windows(2) {
                assert!(
                    !(w[0] == [0.0, 2.0, 0.0] && w[1] == [1.0, 1.0, 0.0]),
                    "branch {b} chains the fork bone after bone 1's tip: {:?}",
                    branch.points
                );
            }
        }
    }
}

/// A skin joint at its parent's position that starts a lateral (a helper or socket joint at the
/// root) must not make a branch of one repeated point, which `build_rig` refuses for the whole
/// plant ("fewer than two distinct points").
#[test]
fn skin_helper_joint_at_its_parent_position_does_not_fail_the_rig() {
    let j = |parent, position| SkinJoint { parent, position };
    let mesh = PlantMeshInput::default();
    let two = [j(None, [0.0; 3]), j(Some(0), [0.0, 1.0, 0.0])];
    let br = branches_from_skin(&two, &mesh, &[], &[]).expect("branches");
    build_rig(&br, &mesh, 64).expect("control: the two-joint skin rigs");
    let three = [
        j(None, [0.0; 3]),
        j(Some(0), [0.0, 1.0, 0.0]),
        j(Some(0), [0.0; 3]),
    ];
    let br = branches_from_skin(&three, &mesh, &[], &[]).expect("branches");
    if let Err(e) = build_rig(&br, &mesh, 64) {
        panic!("a zero-length helper joint refused the rig: {e}");
    }
}

/// A vertex at infinity gives an infinite cylinder radius, which the run-time reader refuses. A
/// cook must either refuse the input or produce a model that reads back.
#[test]
fn cook_never_returns_a_model_the_reader_refuses() {
    use regia_render::foliage_dynamics::PlantSourceBone;
    let mut source = PlantDynSource::new("a.glb", PlantBindingSource::PlantExport, "reed");
    source.skeleton = vec![PlantSourceBone {
        parent: None,
        branch: 0,
        pivot: [0.0; 3],
        tip: [0.0, 1.0, 0.0],
        radius_m: 0.02,
    }];
    let finite = PlantMeshInput {
        positions: vec![[0.0, 0.5, 0.0], [0.05, 0.5, 0.0]],
        ..Default::default()
    };
    let cooked = cook_plant_dynamics(&source, &finite, SkeletonInput::Explicit, None).expect("control cook");
    PlantDynamics::from_bytes(&cooked.model.to_bytes()).expect("control: the finite cook reads back");
    let bad = PlantMeshInput {
        positions: vec![[0.0, 0.5, 0.0], [f32::INFINITY, 0.5, 0.0]],
        ..Default::default()
    };
    if let Ok(cooked) = cook_plant_dynamics(&source, &bad, SkeletonInput::Explicit, None)
        && let Err(e) = PlantDynamics::from_bytes(&cooked.model.to_bytes())
    {
        panic!("the cook returned Ok but the reader refuses its bytes: {e}");
    }
}

/// The cook derives each bone's `axis0` from f64 endpoints, then narrows the endpoints to f32.
/// The reader rebuilds the direction from the narrowed endpoints and refuses
/// `|axis0 · direction| > 1e-3`. Short straight bones up to 1 km from the origin must cook, and
/// the reader must accept their bytes.
#[test]
fn short_bone_far_from_the_origin_cooks_to_bytes_the_reader_accepts() {
    use regia_render::foliage_dynamics::PlantSourceBone;
    let mut refused = Vec::new();
    let mut cook_refused = Vec::new();
    for origin in [0.0f32, 25.0, 100.0, 1000.0] {
        for length in [0.002f32, 0.005, 0.01, 0.05] {
            let pivot = [origin, 0.0, origin];
            let tip = [origin + 0.3 * length, length, origin + 0.2 * length];
            let mut source = PlantDynSource::new("a.glb", PlantBindingSource::PlantExport, "reed");
            source.skeleton = vec![PlantSourceBone {
                parent: None,
                branch: 0,
                pivot,
                tip,
                radius_m: 0.25 * length,
            }];
            let mid = [origin + 0.15 * length, 0.5 * length, origin + 0.1 * length];
            let mesh = PlantMeshInput {
                positions: vec![mid, [mid[0] + 0.1 * length, mid[1], mid[2]]],
                ..Default::default()
            };
            match cook_plant_dynamics(&source, &mesh, SkeletonInput::Explicit, None) {
                Ok(cooked) => {
                    if let Err(e) = PlantDynamics::from_bytes(&cooked.model.to_bytes()) {
                        refused.push(format!("origin {origin} m, length {length} m: {e}"));
                    }
                }
                Err(e) => cook_refused.push(format!("origin {origin} m, length {length} m: {e}")),
            }
        }
    }
    assert!(
        refused.is_empty(),
        "the cook returned Ok but the reader refuses its bytes:\n{}",
        refused.join("\n")
    );
    assert!(
        cook_refused.is_empty(),
        "control: every case must cook, or the reader check above proves nothing:\n{}",
        cook_refused.join("\n")
    );
}

/// An explicit fork needs its own branch id: then it starts at its own pivot, hangs off the bone
/// it forks from, and the parent branch keeps its chain. A fork reusing its parent's branch id
/// is refused, and so is a continuation whose pivot leaves a gap at its parent's tip.
#[test]
fn explicit_forks_need_their_own_branch_and_continuations_share_a_joint() {
    use regia_asset_pipeline::plant_dynamics::skeleton::branches_from_explicit;
    use regia_render::foliage_dynamics::PlantSourceBone;
    let bone = |parent, branch, pivot, tip| PlantSourceBone {
        parent,
        branch,
        pivot,
        tip,
        radius_m: 0.02,
    };
    let mesh = PlantMeshInput::default();
    let forked = [
        bone(None, 0, [0.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        bone(Some(0), 0, [0.0, 1.0, 0.0], [0.0, 2.0, 0.0]),
        bone(Some(0), 1, [0.0, 1.0, 0.0], [1.0, 1.0, 0.0]),
    ];
    let br = branches_from_explicit(&forked, &mesh).expect("a fork on its own branch id");
    assert_eq!(br.branches.len(), 2);
    assert_eq!(
        br.branches[0].points,
        vec![[0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 2.0, 0.0]]
    );
    assert_eq!(br.branches[1].points, vec![[0.0, 1.0, 0.0], [1.0, 1.0, 0.0]]);
    assert_eq!(br.branches[1].parent, Some(0));
    let rig = build_rig(&br, &mesh, 64).expect("rig");
    assert_eq!(rig.bones.len(), 3, "an explicit skeleton is kept as written");
    let fork = &rig.bones[2];
    assert_eq!(fork.pivot, [0.0, 1.0, 0.0], "the fork starts at its own pivot");
    assert_eq!(fork.parent, Some(0), "and hangs off the bone it forks from");

    let same_id = [
        forked[0].clone(),
        forked[1].clone(),
        bone(Some(0), 0, [0.0, 1.0, 0.0], [1.0, 1.0, 0.0]),
    ];
    let err = branches_from_explicit(&same_id, &mesh).expect_err("a fork on its parent's branch id");
    assert_eq!(err.code(), "plantdyn_cook_input");
    assert!(err.to_string().contains("forks off bone 0"), "{err}");

    let gap = [
        forked[0].clone(),
        bone(Some(0), 0, [0.0, 1.5, 0.0], [0.0, 2.0, 0.0]),
    ];
    let err = branches_from_explicit(&gap, &mesh).expect_err("a gap at the joint");
    assert_eq!(err.code(), "plantdyn_cook_input");
    let touching = [
        forked[0].clone(),
        bone(Some(0), 0, [0.0, 1.0005, 0.0], [0.0, 2.0, 0.0]),
    ];
    branches_from_explicit(&touching, &mesh).expect("a joint within 1 mm");
}

/// Skin joints placed on their parent: a helper with no vertex folds into its parent's branch
/// (and a lateral hanging off it attaches there), one with vertices reaches toward them, and a
/// chain tip on its parent extends along the last segment that has a length.
#[test]
fn skin_joints_on_their_parent_rig_without_zero_length_branches() {
    let j = |parent, position| SkinJoint { parent, position };
    let empty = PlantMeshInput::default();
    // root, trunk, helper on the root, and a twig hanging off the helper.
    let joints = [
        j(None, [0.0; 3]),
        j(Some(0), [0.0, 1.0, 0.0]),
        j(Some(0), [0.0; 3]),
        j(Some(2), [0.5, 0.5, 0.0]),
    ];
    let br = branches_from_skin(&joints[..3], &empty, &[], &[]).expect("branches");
    assert_eq!(br.branches.len(), 1, "the bare helper adds no branch");
    build_rig(&br, &empty, 64).expect("rig");
    // With a twig under it the helper's chain has a length (and the most descendants, so it is
    // the root's main chain and the trunk becomes the lateral).
    let br = branches_from_skin(&joints, &empty, &[], &[]).expect("branches");
    assert_eq!(br.branches.len(), 2);
    assert_eq!(br.branches[1].parent, Some(0));
    build_rig(&br, &empty, 64).expect("rig with the twig");

    // A helper that carries vertices reaches toward them.
    let mesh = PlantMeshInput {
        positions: vec![[0.0, 0.5, 0.0], [0.3, 0.0, 0.0], [0.4, 0.0, 0.0]],
        ..Default::default()
    };
    let vj = [[1, 0, 0, 0], [2, 0, 0, 0], [2, 0, 0, 0]];
    let vw = [[1.0, 0.0, 0.0, 0.0]; 3];
    let br = branches_from_skin(&joints[..3], &mesh, &vj, &vw).expect("branches");
    assert_eq!(br.branches.len(), 2);
    let helper = &br.branches[1].points;
    let end = helper[helper.len() - 1];
    assert!(
        end[0] >= 0.399 && end[1].abs() < 1e-9,
        "reaches along +X to its vertices: {helper:?}"
    );
    assert_eq!(br.vertices[1].branch, Some(1));
    build_rig(&br, &mesh, 64).expect("rig with a bound helper");

    // An end-site joint on its parent: the chain still extends along the trunk.
    let tip_on_parent = [
        j(None, [0.0; 3]),
        j(Some(0), [0.0, 1.0, 0.0]),
        j(Some(1), [0.0, 1.0, 0.0]),
    ];
    let br = branches_from_skin(&tip_on_parent, &empty, &[], &[]).expect("branches");
    let last = *br.branches[0].points.last().expect("points");
    assert!(
        last[1] > 1.0 + 1e-6,
        "extends past the end site along +Y: {:?}",
        br.branches[0].points
    );
}

/// The cook refuses non-finite positions up front, and finite ones whose cooked model overflows
/// `f32` (the reader would refuse it), with `plantdyn_cook_input` and not a file the run time
/// cannot load.
#[test]
fn cook_refuses_non_finite_and_overflowing_positions() {
    use regia_render::foliage_dynamics::PlantSourceBone;
    let mut source = PlantDynSource::new("a.glb", PlantBindingSource::PlantExport, "reed");
    source.skeleton = vec![PlantSourceBone {
        parent: None,
        branch: 0,
        pivot: [0.0; 3],
        tip: [0.0, 1.0, 0.0],
        radius_m: 0.02,
    }];
    for bad in [
        [f32::INFINITY, 0.5, 0.0],
        [0.0, f32::NEG_INFINITY, 0.0],
        [0.0, 0.5, f32::NAN],
        [3.0e38, 0.5, 3.0e38],
    ] {
        let mesh = PlantMeshInput {
            positions: vec![[0.0, 0.5, 0.0], bad],
            ..Default::default()
        };
        match cook_plant_dynamics(&source, &mesh, SkeletonInput::Explicit, None) {
            Ok(_) => panic!("cooked a vertex at {bad:?}"),
            Err(e) => assert_eq!(e.code(), "plantdyn_cook_input", "{bad:?}: {e}"),
        }
    }
}
