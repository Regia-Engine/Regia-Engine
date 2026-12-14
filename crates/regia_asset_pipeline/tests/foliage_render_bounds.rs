// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 14 "Bounds" (ADR-10997): the run-time cluster motion radius of a cooked plant
//! contains every displaced vertex and is at most twice the true maximum. No GPU.

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_asset_pipeline::meshlet::{MeshletSettings, build_meshlet_mesh};
use regia_asset_pipeline::plant_dynamics::{PlantExportMesh, SkeletonInput, cook_plant_dynamics};
use regia_procgen::exec::StaticSnapshot;
use regia_procgen::plant::{ExportJob, starter};
use regia_procgen::{CancelToken, Evaluator, ProcGraph, ProcNodeRegistry, RunInputs, SettingValue};
use regia_render::foliage_dynamics::{
    ClusterMotionTable, MotionExtras, PlantBindingSource, PlantDynSource, PlantDynamics, cull_radius,
};

/// A deterministic generator (xorshift64*), so the states are seeded.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let x = self.0.wrapping_mul(0x2545_f491_4f6c_dd1d);
        (x >> 11) as f64 / (1u64 << 53) as f64
    }
    fn signed(&mut self) -> f64 {
        2.0 * self.next() - 1.0
    }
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

/// The modal state of one random state: wind (static response to a random wind load), contact
/// (wind plus point forces at two bone tips) or uniform `q`, scaled so the largest joint angle
/// is up to `max_angle` radians.
fn random_q(model: &PlantDynamics, rng: &mut Rng, kind: usize, max_angle: f64) -> Vec<f64> {
    let (nb, ns, nk) = (model.bones.len(), model.sample_points.len(), model.modes.len());
    let heading = std::f64::consts::TAU * rng.next();
    let forces: Vec<[f64; 3]> = (0..ns)
        .map(|_| {
            let gust = 1.0 + 0.3 * rng.signed();
            [
                heading.cos() * gust + 0.3 * rng.signed(),
                0.1 * rng.signed(),
                heading.sin() * gust + 0.3 * rng.signed(),
            ]
        })
        .collect();
    let tips: Vec<(usize, [f64; 3])> = if kind == 1 {
        (0..2)
            .map(|_| {
                let b = ((rng.next() * nb as f64) as usize).min(nb - 1);
                (b, [rng.signed(), rng.signed(), rng.signed()])
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut q: Vec<f64> = (0..nk)
        .map(|k| {
            if kind == 2 {
                return rng.signed();
            }
            let mut f = 0.0;
            for (s, force) in forces.iter().enumerate() {
                let w = model.wind_projections[k * ns + s];
                f += (0..3).map(|c| f64::from(w[c]) * force[c]).sum::<f64>();
            }
            for (b, force) in &tips {
                let d = model.displacement_shapes[k * nb + b];
                f += (0..3).map(|c| f64::from(d[c]) * force[c]).sum::<f64>();
            }
            f / f64::from(model.modes[k].omega).powi(2)
        })
        .collect();
    let probe = model.bone_angles(&q, &[]);
    let peak = probe
        .iter()
        .map(|a| a[0].hypot(a[1]))
        .fold(0.0f64, f64::max)
        .max(1e-12);
    let scale = max_angle * rng.next() / peak;
    for x in &mut q {
        *x *= scale;
    }
    q
}

/// Spec 141 § 14 Bounds: over 10⁴ random states (wind, contact with a per-joint correction in the
/// pose as T2 holds it, uniform `q`; joint angles up to 1.2 rad, the soft clamp on) every
/// displaced vertex lies inside its cluster's sphere grown by the cluster radius, and that radius
/// is never more than 2x the cluster's true largest displacement. Clusters that moved less than
/// 0.1 mm are left out of the ratio (not of the containment check). The interpolated frame between
/// two ticks is checked against [`cull_radius`] of the two ticks.
#[test]
fn cluster_bounds_contain_motion() {
    let job = broadleaf_job(7, 4);
    let export = PlantExportMesh::from_plant_mesh(&job.mesh);
    let meshlets = build_meshlet_mesh(
        &export.mesh.positions,
        &export.mesh.indices,
        &MeshletSettings::default(),
    )
    .expect("meshlets");
    let mut source = PlantDynSource::new(
        "plants/broadleaf.glb",
        PlantBindingSource::PlantExport,
        "broadleaf_tree",
    );
    source.bone_budget = 256;
    let model = cook_plant_dynamics(
        &source,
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
    let clusters: Vec<&[u32]> = meshlets
        .meshlets
        .iter()
        .map(|m| {
            let start = m.vertex_offset as usize;
            &meshlets.vertices[start..start + m.vertex_count as usize]
        })
        .collect();
    let table = ClusterMotionTable::new(&model, &export.mesh.positions, &clusters).expect("table");
    assert_eq!(table.cluster_count(), clusters.len());
    let rest: Vec<[f64; 3]> = export.mesh.positions.iter().map(|p| p.map(f64::from)).collect();
    let extras = MotionExtras::default();
    let mut rng = Rng(0x5eed_1410);
    let states = 10_000;
    let mut worst = 0.0f64;
    let mut worst_by_kind = [0.0f64; 3];
    let mut ratios: Vec<f64> = Vec::new();
    let mut checked = 0usize;
    let mut previous: Option<(Vec<[f64; 3]>, Vec<f64>)> = None;
    for state in 0..states {
        let kind = state % 3;
        let q = random_q(&model, &mut rng, kind, 1.2);
        let mut angles = model.bone_angles(&q, &[]);
        if kind == 1 {
            // A T2 contact correction held in the pose: a random subtree's joints bent further.
            let b0 = ((rng.next() * angles.len() as f64) as usize).min(angles.len() - 1);
            for a in angles.iter_mut().skip(b0).take(32) {
                a[0] += 0.3 * rng.signed();
                a[1] += 0.3 * rng.signed();
            }
        }
        let poses = model.pose(&angles, true);
        let posed: Vec<[f64; 3]> = (0..rest.len())
            .map(|v| model.deform_vertex(&poses, v, rest[v]))
            .collect();
        let radii: Vec<f64> = (0..clusters.len())
            .map(|c| table.cluster_radius(&model, c, &q, Some(&poses), &extras))
            .collect();
        for (c, verts) in clusters.iter().enumerate() {
            let mut true_max = 0.0f64;
            for &v in *verts {
                let v = v as usize;
                let d = (0..3)
                    .map(|k| (posed[v][k] - rest[v][k]).powi(2))
                    .sum::<f64>()
                    .sqrt();
                assert!(
                    d <= radii[c] + 1e-6,
                    "state {state} (kind {kind}), cluster {c}: vertex {v} moved {d} m, radius {} m",
                    radii[c]
                );
                true_max = true_max.max(d);
                checked += 1;
            }
            if true_max > 1e-4 {
                let ratio = radii[c] / true_max;
                worst = worst.max(ratio);
                worst_by_kind[kind] = worst_by_kind[kind].max(ratio);
                ratios.push(ratio);
            }
        }
        // The frame between this tick and the last: the cull reads the larger radius.
        if let Some((prev_posed, prev_radii)) = &previous {
            let t = rng.next();
            for (c, verts) in clusters.iter().enumerate() {
                let r = cull_radius(prev_radii[c], radii[c]);
                for &v in *verts {
                    let v = v as usize;
                    let d = (0..3)
                        .map(|k| ((1.0 - t) * prev_posed[v][k] + t * posed[v][k] - rest[v][k]).powi(2))
                        .sum::<f64>()
                        .sqrt();
                    assert!(
                        d <= r + 1e-6,
                        "state {state}, frame between ticks, cluster {c}: {d} > {r}"
                    );
                }
            }
        }
        previous = Some((posed, radii));
    }
    ratios.sort_by(f64::total_cmp);
    let pct = |p: f64| ratios[((ratios.len() - 1) as f64 * p) as usize];
    println!(
        "{} clusters, {checked} vertex checks over {states} states; radius / true max: worst {worst:.3} \
         (wind {:.3}, contact {:.3}, uniform {:.3}), median {:.3}, p99 {:.3}",
        clusters.len(),
        worst_by_kind[0],
        worst_by_kind[1],
        worst_by_kind[2],
        pct(0.5),
        pct(0.99)
    );
    assert!(
        worst <= 2.0,
        "the grown radius is at most 2x the true maximum: {worst}"
    );
}

/// The extras grow every cluster by the flutter amplitude and the wave (spec 141 § 5.7), and a
/// model's calm state grows nothing.
#[test]
fn calm_plants_grow_by_nothing() {
    let job = broadleaf_job(7, 3);
    let export = PlantExportMesh::from_plant_mesh(&job.mesh);
    let meshlets = build_meshlet_mesh(
        &export.mesh.positions,
        &export.mesh.indices,
        &MeshletSettings::default(),
    )
    .expect("meshlets");
    let source = PlantDynSource::new(
        "plants/broadleaf.glb",
        PlantBindingSource::PlantExport,
        "broadleaf_tree",
    );
    let model = cook_plant_dynamics(
        &source,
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
    let clusters: Vec<&[u32]> = meshlets
        .meshlets
        .iter()
        .map(|m| &meshlets.vertices[m.vertex_offset as usize..(m.vertex_offset + m.vertex_count) as usize])
        .collect();
    let table = ClusterMotionTable::new(&model, &export.mesh.positions, &clusters).expect("table");
    let q = vec![0.0; model.modes.len()];
    let poses = model.pose(&model.bone_angles(&q, &[]), true);
    let calm = MotionExtras::default();
    for c in 0..clusters.len() {
        assert!(table.cluster_radius(&model, c, &q, Some(&poses), &calm) < 1e-6);
        assert!(table.cluster_radius(&model, c, &q, None, &calm) < 1e-9);
    }
    let wave = MotionExtras {
        flutter_m: 0.02,
        wave_height_m: 0.3,
        ..MotionExtras::default()
    };
    for c in 0..clusters.len() {
        let r = table.cluster_radius(&model, c, &q, None, &wave);
        assert!((r - 0.32).abs() < 1e-6, "{r}");
    }
    // A cluster count that does not match the cooked table is refused.
    assert!(ClusterMotionTable::new(&model, &export.mesh.positions, &clusters[1..]).is_err());
    let bad: Vec<&[u32]> = vec![&[u32::MAX]; clusters.len()];
    assert!(ClusterMotionTable::new(&model, &export.mesh.positions, &bad).is_err());
}
