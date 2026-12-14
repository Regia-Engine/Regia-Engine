// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 14 "Auto-rig" bars and the § 9.2 / § 11.2 rows (ADR-10995): the auto-rig against
//! every spec 68 plant export of the starter library, a corpus static shrub (CC0 fixture,
//! `tests/fixtures/plants/static_shrub.gltf`), determinism, the bone budget, the frequency-band
//! warning and the adopt migrator's write order. No GPU.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use regia_asset_pipeline::plant_dynamics::skeleton::branches_from_plant_export;
use regia_asset_pipeline::plant_dynamics::{
    AdoptOptions, AutoRigOptions, PlantDynCookError, PlantExportMesh, PlantMeshInput, RigBranch, RigBranches,
    SkeletonInput, SwayParams, WindHints, adopt_paths, adopt_plant, adopt_plant_files, auto_rig_mesh,
    build_rig, cook_plant_dynamics, explicit_skeleton, load_plant_mesh,
};
use regia_procgen::exec::StaticSnapshot;
use regia_procgen::plant::{ExportJob, starter};
use regia_procgen::{CancelToken, Evaluator, ProcGraph, ProcNodeRegistry, RunInputs, SettingValue};
use regia_render::foliage_dynamics::{
    FOLIAGE_PRESETS, PlantBindingSource, PlantBoneOverride, PlantDynSource, PlantDynamics, foliage_preset,
};

fn export_job(graph: &str, seed: u32, steps: i64) -> ExportJob {
    let text = starter(graph).expect("starter ships");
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

/// The spec 68 test library: every starter plant graph, two seeds each, at the largest of a few
/// small growth step counts whose export fits the 256-bone cap (the quarter rule gives every
/// branch at least four bones, so a 100-branch conifer cannot be matched under the cap).
fn library() -> Vec<(String, PlantExportMesh)> {
    let mut out = Vec::new();
    for (graph, steps) in [
        ("starter/plant_broadleaf.pgraph.ron", &[4i64][..]),
        ("starter/plant_broadleaf.pgraph.ron", &[5][..]),
        ("starter/plant_conifer.pgraph.ron", &[4, 3, 2][..]),
        ("starter/plant_bush.pgraph.ron", &[6, 5, 4, 3, 2][..]),
    ] {
        for seed in [7u32, 11] {
            for (k, &step) in steps.iter().enumerate() {
                let job = export_job(graph, seed, step);
                let export = PlantExportMesh::from_plant_mesh(&job.mesh);
                let segments = reference(&export).segments;
                if segments > 256 && k + 1 < steps.len() {
                    println!(
                        "{graph} steps {step} seed {seed}: {segments} segments, over the cap; fewer steps"
                    );
                    continue;
                }
                let name = format!(
                    "{} steps {step} seed {seed}",
                    graph.trim_start_matches("starter/")
                );
                out.push((name, export));
                break;
            }
        }
    }
    out
}

fn dist(a: [f64; 3], b: [f64; 3]) -> f64 {
    (0..3).map(|k| (a[k] - b[k]).powi(2)).sum::<f64>().sqrt()
}

/// Arc length along `pts` of the point nearest `p`.
fn arc_of(pts: &[[f64; 3]], p: [f64; 3]) -> f64 {
    let mut best = (0.0, f64::INFINITY);
    let mut u0 = 0.0;
    for w in pts.windows(2) {
        let d: Vec<f64> = (0..3).map(|k| w[1][k] - w[0][k]).collect();
        let len2: f64 = d.iter().map(|x| x * x).sum();
        let t = if len2 > 0.0 {
            ((0..3).map(|k| (p[k] - w[0][k]) * d[k]).sum::<f64>() / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let q = [w[0][0] + t * d[0], w[0][1] + t * d[1], w[0][2] + t * d[2]];
        let dd = dist(p, q);
        if dd < best.1 {
            best = (u0 + t * len2.sqrt(), dd);
        }
        u0 += len2.sqrt();
    }
    best.0
}

/// The polyline cut at arc length `u`.
fn cut(pts: &[[f64; 3]], u: f64) -> Vec<[f64; 3]> {
    let mut out = vec![pts[0]];
    let mut acc = 0.0;
    for w in pts.windows(2) {
        let len = dist(w[0], w[1]);
        if acc + len >= u {
            let t = if len > 0.0 { (u - acc) / len } else { 0.0 };
            out.push([0, 1, 2].map(|k| w[0][k] + t * (w[1][k] - w[0][k])));
            return out;
        }
        out.push(w[1]);
        acc += len;
    }
    out
}

/// The export's meshed branches (the branches with bark in the mesh, each cut where its tube
/// ends), their pivots and their segments under the quarter rule (spec 141 § 3.1).
struct ExportReference {
    pivots: Vec<[f64; 3]>,
    segments: usize,
}

fn reference(export: &PlantExportMesh) -> ExportReference {
    let branches =
        branches_from_plant_export(&export.skeleton, &export.mesh, &export.wind, &export.wind_pivot)
            .expect("export branches");
    let nb = branches.branches.len();
    let mut reach = vec![None::<f64>; nb];
    for (v, a) in branches.vertices.iter().enumerate() {
        if a.leaf || export.wind[v][3] > 0.5 {
            continue;
        }
        if let Some(b) = a.branch {
            let u = arc_of(
                &branches.branches[b].points,
                export.mesh.positions[v].map(f64::from),
            );
            reach[b] = Some(reach[b].map_or(u, |r: f64| r.max(u)));
        }
    }
    let mut keep: Vec<usize> = Vec::new();
    let mut new_index = vec![None; nb];
    for (b, r) in reach.iter().enumerate() {
        if r.is_some_and(|r| r > 1e-4) {
            new_index[b] = Some(keep.len());
            keep.push(b);
        }
    }
    let meshed = RigBranches {
        branches: keep
            .iter()
            .map(|&b| {
                let br = &branches.branches[b];
                RigBranch {
                    points: cut(&br.points, reach[b].unwrap_or(0.0)),
                    radii: Vec::new(),
                    parent: br.parent.and_then(|p| new_index[p]),
                    level: br.level,
                }
            })
            .collect(),
        vertices: Vec::new(),
        fixed_joints: false,
    };
    ExportReference {
        pivots: meshed.branches.iter().map(|b| b.points[0]).collect(),
        segments: meshed.branches.iter().map(|b| quarter_segments(&b.points)).sum(),
    }
}

/// Bones the quarter rule gives a polyline (spec 141 § 3.1, as `build_rig` splits it): every
/// segment split into `ceil(len / (L / 4))`.
fn quarter_segments(points: &[[f64; 3]]) -> usize {
    let lens: Vec<f64> = points
        .windows(2)
        .map(|w| dist(w[0], w[1]))
        .filter(|l| *l >= 1e-6)
        .collect();
    let total: f64 = lens.iter().sum();
    lens.iter()
        .map(|l| ((l / (0.25 * total)) - 1e-9).ceil().max(1.0) as usize)
        .sum()
}

/// Every bone joint (pivots and tips) of an auto-rig result.
fn joints(branches: &RigBranches) -> Vec<[f64; 3]> {
    branches
        .branches
        .iter()
        .flat_map(|b| b.points.iter().copied())
        .collect()
}

fn check_export(name: &str, export: &PlantExportMesh, hinted: bool) -> (usize, usize, f64) {
    let reference = reference(export);
    let budget = reference.segments.min(256) as u32;
    let hints = WindHints {
        wind: &export.wind,
        wind_pivot: &export.wind_pivot,
    };
    let options = AutoRigOptions {
        root: None,
        bone_budget: budget,
        hints: hinted.then_some(hints),
    };
    let rig = auto_rig_mesh(&export.mesh, &options).expect("auto-rigs");
    let js = joints(&rig.branches);
    let misses: Vec<f64> = reference
        .pivots
        .iter()
        .map(|p| js.iter().map(|j| dist(*p, *j)).fold(f64::INFINITY, f64::min))
        .collect();
    let worst = misses.iter().copied().fold(0.0f64, f64::max);
    for (i, m) in misses.iter().enumerate() {
        if *m > 0.02 {
            println!(
                "  {name}: export branch {i} pivot {:?} is {:.1} mm from a joint",
                reference.pivots[i],
                m * 1e3
            );
        }
    }
    if !rig.report.floating_points.is_empty() {
        println!("  {name}: floating parts at {:?}", rig.report.floating_points);
    }
    let bones = rig.report.bones;
    println!(
        "{name} ({}): export {} meshed branches, {} segments; auto-rig {} branches, {bones} bones, worst pivot \
         {:.1} mm, {} leaf clusters, {} floating, {} unbound",
        if hinted { "hints" } else { "geometry only" },
        reference.pivots.len(),
        reference.segments,
        rig.report.branches,
        worst * 1e3,
        rig.report.leaf_clusters,
        rig.report.floating_components,
        rig.report.unbound_vertices,
    );
    (reference.segments, bones, worst)
}

#[test]
fn auto_rig_matches_plant_exports() {
    let lib = library();
    assert!(lib.len() >= 8);
    for (name, export) in &lib {
        for hinted in [true, false] {
            let (segments, bones, worst) = check_export(name, export, hinted);
            assert!(
                segments <= 256,
                "{name}: the library plant fits the 256-bone cap ({segments})"
            );
            assert!(
                worst <= 0.05,
                "{name} (hints {hinted}): an export branch pivot is {:.1} mm from the nearest bone joint",
                worst * 1e3
            );
            let ratio = bones as f64 / segments as f64;
            assert!(
                (0.9..=1.1).contains(&ratio),
                "{name} (hints {hinted}): {bones} bones against {segments} export segments"
            );
        }
    }
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/plants")
        .join(name)
}

#[test]
fn review_adopt_failed_source_publish_preserves_existing_binary() {
    let file = load_plant_mesh(&fixture("static_shrub.gltf")).expect("loads");
    let dir = regia_test_utils::unique_temp_dir("review_adopt_rollback");
    let ron = dir.join("shrub.plantdyn.ron");
    let bin = dir.join("shrub.plantdyn.bin");
    // A directory at the source destination deterministically fails its final rename,
    // after the cooked destination has already been replaced.
    std::fs::create_dir(&ron).expect("source blocker");
    let old_binary = b"previous cooked model must survive failed adoption";
    std::fs::write(&bin, old_binary).expect("existing binary");
    let mut options = AdoptOptions::new("plants/static_shrub.gltf");
    options.preset = Some("shrub".into());
    options.bone_budget = 16;
    let error = adopt_plant_files(&file.mesh, &options, &ron, &bin).expect_err("source publish fails");
    let remaining = std::fs::read(&bin);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(error.code(), "plantdyn_cook_write");
    assert_eq!(
        remaining.as_deref().ok(),
        Some(old_binary.as_slice()),
        "a failed adopt must preserve the previously published binary"
    );
}

#[test]
fn review_auto_rig_tiny_budget_keeps_long_branch_minimum() {
    // A straight two-meter stem with eight vertices on each of seventeen rings.
    // Spec 141 section 9.1 requires four segments for a branch longer than one meter.
    let mut mesh = PlantMeshInput::default();
    for ring in 0..=16 {
        for side in 0..8 {
            let angle = std::f32::consts::TAU * side as f32 / 8.0;
            mesh.positions
                .push([0.05 * angle.cos(), ring as f32 / 8.0, 0.05 * angle.sin()]);
        }
    }
    for ring in 0..16u32 {
        for side in 0..8u32 {
            let a = ring * 8 + side;
            let b = ring * 8 + (side + 1) % 8;
            mesh.indices.extend([a, b, a + 8, b, b + 8, a + 8]);
        }
    }
    let feasible = auto_rig_mesh(
        &mesh,
        &AutoRigOptions {
            bone_budget: 4,
            ..AutoRigOptions::default()
        },
    )
    .expect("four bones can rig the stem");
    assert_eq!(feasible.branches.branches.len(), 1, "one continuous stem");
    assert_eq!(feasible.report.bones, 4);
    for bone_budget in 1..=3 {
        let options = AutoRigOptions {
            bone_budget,
            ..AutoRigOptions::default()
        };
        // An infeasible budget may be refused; a successful rig must honor the
        // documented long-branch invariant instead of silently coarsening the stem.
        if let Ok(rig) = auto_rig_mesh(&mesh, &options) {
            assert_eq!(rig.branches.branches.len(), 1, "one continuous stem");
            let branch = &rig.branches.branches[0];
            assert!(branch.points.last().expect("tip")[1] - branch.points[0][1] > 1.0);
            assert!(
                branch.points.len() >= 5,
                "budget {bone_budget}: a successful long-branch rig needs at least four segments, got {}",
                branch.points.len() - 1
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn review_adopt_does_not_follow_preexisting_temporary_symlink() {
    let file = load_plant_mesh(&fixture("static_shrub.gltf")).expect("loads");
    let dir = regia_test_utils::unique_temp_dir("review_adopt_temp_link");
    let outside = regia_test_utils::unique_temp_dir("review_adopt_temp_victim");
    let victim = outside.join("keep.bin");
    let sentinel = b"unrelated file outside the output directory";
    std::fs::write(&victim, sentinel).expect("victim");
    let ron = dir.join("shrub.plantdyn.ron");
    let bin = dir.join("shrub.plantdyn.bin");
    let temporary = dir.join(format!("shrub.plantdyn.bin.tmp{}", std::process::id()));
    std::os::unix::fs::symlink(&victim, temporary).expect("preexisting link");
    let mut options = AdoptOptions::new("plants/static_shrub.gltf");
    options.preset = Some("shrub".into());
    options.bone_budget = 16;
    let _result = adopt_plant_files(&file.mesh, &options, &ron, &bin);
    let remaining = std::fs::read(&victim).expect("victim still readable");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
    assert!(
        remaining == sentinel,
        "temporary creation must not truncate a symlink target (found {} bytes)",
        remaining.len()
    );
}

fn straight_stem_mesh(height_m: f32) -> PlantMeshInput {
    let mut mesh = PlantMeshInput::default();
    for ring in 0..=16 {
        for side in 0..8 {
            let angle = std::f32::consts::TAU * side as f32 / 8.0;
            mesh.positions.push([
                0.05 * angle.cos(),
                height_m * ring as f32 / 16.0,
                0.05 * angle.sin(),
            ]);
        }
    }
    for ring in 0..16u32 {
        for side in 0..8u32 {
            let a = ring * 8 + side;
            let b = ring * 8 + (side + 1) % 8;
            mesh.indices.extend([a, b, a + 8, b, b + 8, a + 8]);
        }
    }
    mesh
}

#[test]
fn fix_adopt_failed_source_publish_leaves_no_temps_and_preserves_binary() {
    let file = load_plant_mesh(&fixture("static_shrub.gltf")).expect("loads");
    let dir = regia_test_utils::unique_temp_dir("fix_adopt_rollback_clean");
    let ron = dir.join("shrub.plantdyn.ron");
    let bin = dir.join("shrub.plantdyn.bin");
    std::fs::create_dir(&ron).expect("source blocker");
    let old_binary = b"previous cooked binary bytes";
    std::fs::write(&bin, old_binary).expect("existing binary");
    let mut options = AdoptOptions::new("plants/static_shrub.gltf");
    options.preset = Some("shrub".into());
    options.bone_budget = 16;
    let error = adopt_plant_files(&file.mesh, &options, &ron, &bin).expect_err("source publish fails");
    assert_eq!(error.code(), "plantdyn_cook_write");
    assert_eq!(
        std::fs::read(&bin).ok().as_deref(),
        Some(old_binary.as_slice()),
        "previous binary must stay intact"
    );
    let mut entries: Vec<String> = std::fs::read_dir(&dir)
        .expect("list")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        entries,
        vec!["shrub.plantdyn.bin".to_string(), "shrub.plantdyn.ron".to_string()],
        "no staging or backup files may remain after rollback: {entries:?}"
    );
}

#[cfg(unix)]
#[test]
fn fix_adopt_staging_refuses_symlink_and_writes_regular_files() {
    let file = load_plant_mesh(&fixture("static_shrub.gltf")).expect("loads");
    let dir = regia_test_utils::unique_temp_dir("fix_adopt_staging_links");
    let outside = regia_test_utils::unique_temp_dir("fix_adopt_staging_victims");
    let bin_victim = outside.join("victim.bin");
    let ron_victim = outside.join("victim.ron");
    let bin_sentinel = b"outside bin sentinel";
    let ron_sentinel = b"outside ron sentinel";
    std::fs::write(&bin_victim, bin_sentinel).expect("bin victim");
    std::fs::write(&ron_victim, ron_sentinel).expect("ron victim");
    let ron = dir.join("shrub.plantdyn.ron");
    let bin = dir.join("shrub.plantdyn.bin");
    let pid = std::process::id();
    std::os::unix::fs::symlink(&bin_victim, dir.join(format!("shrub.plantdyn.bin.tmp{pid}")))
        .expect("bin tmp link");
    std::os::unix::fs::symlink(&ron_victim, dir.join(format!("shrub.plantdyn.ron.tmp{pid}")))
        .expect("ron tmp link");
    let mut options = AdoptOptions::new("plants/static_shrub.gltf");
    options.preset = Some("shrub".into());
    options.bone_budget = 16;
    let outcome = adopt_plant_files(&file.mesh, &options, &ron, &bin).expect("adopts safely");
    assert_eq!(outcome.written.as_ref(), Some(&(ron.clone(), bin.clone())));
    let bin_meta = std::fs::symlink_metadata(&bin).expect("bin meta");
    let ron_meta = std::fs::symlink_metadata(&ron).expect("ron meta");
    let bin_after = std::fs::read(&bin_victim).expect("bin victim");
    let ron_after = std::fs::read(&ron_victim).expect("ron victim");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
    assert!(
        !bin_meta.file_type().is_symlink() && bin_meta.is_file(),
        "published binary must be a regular file"
    );
    assert!(
        !ron_meta.file_type().is_symlink() && ron_meta.is_file(),
        "published source must be a regular file"
    );
    assert_eq!(bin_after.as_slice(), bin_sentinel, "bin symlink target untouched");
    assert_eq!(ron_after.as_slice(), ron_sentinel, "ron symlink target untouched");
}

#[test]
fn fix_auto_rig_rejects_non_finite_root() {
    let mesh = straight_stem_mesh(2.0);
    for bad in [
        [f32::INFINITY, 0.0, 0.0],
        [0.0, f32::NEG_INFINITY, 0.0],
        [0.0, 0.0, f32::NAN],
    ] {
        let err = auto_rig_mesh(
            &mesh,
            &AutoRigOptions {
                root: Some(bad),
                bone_budget: 8,
                ..AutoRigOptions::default()
            },
        )
        .expect_err("non-finite root must be refused");
        assert_eq!(err.code(), "plantdyn_cook_input", "root {bad:?}");
    }
}

#[test]
fn fix_tiny_budget_refuses_long_stem_and_allows_short_stem() {
    let tall = straight_stem_mesh(2.0);
    for bone_budget in 1..=3 {
        let err = auto_rig_mesh(
            &tall,
            &AutoRigOptions {
                bone_budget,
                ..AutoRigOptions::default()
            },
        )
        .expect_err("budgets 1..=3 cannot keep four segments on a branch longer than 1 m");
        assert_eq!(err.code(), "plantdyn_cook_input", "budget {bone_budget}");
    }
    let four = auto_rig_mesh(
        &tall,
        &AutoRigOptions {
            bone_budget: 4,
            ..AutoRigOptions::default()
        },
    )
    .expect("budget 4 fits a 2 m stem");
    assert_eq!(four.report.bones, 4);
    assert_eq!(four.branches.branches[0].points.len(), 5);

    let short = straight_stem_mesh(0.5);
    for bone_budget in 1..=3 {
        let rig = auto_rig_mesh(
            &short,
            &AutoRigOptions {
                bone_budget,
                ..AutoRigOptions::default()
            },
        )
        .expect("a stem at most 1 m tall allows budgets 1..=3");
        assert!(rig.report.bones <= bone_budget as usize);
        assert_eq!(rig.report.long_branches, 0);
    }
}

/// The static shrub fixture: five stems (a welded trunk forking into three, two more from the
/// ground), thirteen twigs as separate tubes inside their stems, 69 leaf clusters (single and
/// crossed cards), no wind attributes and no leaf flags (`tests/fixtures/plants/README.md`).
const SHRUB_LEAF_CLUSTERS: usize = 69;
const SHRUB_WOODY_COMPONENTS: usize = 3 + 13;

#[test]
fn auto_rig_static_shrub() {
    let file = load_plant_mesh(&fixture("static_shrub.gltf")).expect("loads");
    assert!(file.wind.is_none(), "a static mesh carries no wind attributes");
    let mesh = &file.mesh;
    let rig = auto_rig_mesh(mesh, &AutoRigOptions::default()).expect("auto-rigs");
    println!("static shrub: {:?}", rig.report);
    assert_eq!(rig.report.unbound_vertices, 0, "every vertex is on a triangle");
    assert_eq!(
        rig.report.floating_components, 0,
        "every tube joined the skeleton"
    );
    assert_eq!(
        rig.report.woody_components, SHRUB_WOODY_COMPONENTS,
        "trunk, two ground stems, 13 twigs"
    );
    assert_eq!(
        rig.report.leaf_clusters, SHRUB_LEAF_CLUSTERS,
        "every card set is a leaf cluster"
    );
    // One connected skeleton: a single root branch, every other branch reaches it.
    let roots = rig
        .branches
        .branches
        .iter()
        .filter(|b| b.parent.is_none())
        .count();
    assert_eq!(roots, 1, "one connected skeleton");
    for (i, b) in rig.branches.branches.iter().enumerate() {
        let mut cur = b.parent;
        let mut hops = 0;
        while let Some(p) = cur {
            assert!(p < rig.branches.branches.len());
            cur = rig.branches.branches[p].parent;
            hops += 1;
            assert!(hops <= rig.branches.branches.len(), "branch {i}: a parent cycle");
        }
    }
    assert!(
        rig.branches.branches.len() >= 5 + 13,
        "the stems and twigs are branches: {}",
        rig.branches.branches.len()
    );
    // Every vertex bound; leaf vertices rigid to a bone near their cluster.
    let built = build_rig(&rig.branches, mesh, 64).expect("rig");
    assert_eq!(built.binding.len(), mesh.positions.len(), "every vertex bound");
    assert_eq!(
        built.bones.iter().filter(|b| b.parent.is_none()).count(),
        1,
        "one root bone"
    );
    let mut leaf_vertices = 0;
    let mut worst_leaf = 0.0f64;
    for (v, a) in rig.branches.vertices.iter().enumerate() {
        if !a.leaf {
            continue;
        }
        leaf_vertices += 1;
        let bind = built.binding[v];
        assert_eq!(bind.parent_weight, 0, "a leaf moves rigidly with its bone");
        let bone = &built.bones[usize::from(bind.bone)];
        let p = mesh.positions[v].map(f64::from);
        // Distance from the bone's segment.
        let d = {
            let (a, b) = (bone.pivot, bone.tip);
            let ab = [0, 1, 2].map(|k| b[k] - a[k]);
            let l2: f64 = ab.iter().map(|x| x * x).sum();
            let t = if l2 > 0.0 {
                ((0..3).map(|k| (p[k] - a[k]) * ab[k]).sum::<f64>() / l2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            dist(p, [0, 1, 2].map(|k| a[k] + t * ab[k]))
        };
        worst_leaf = worst_leaf.max(d);
    }
    println!(
        "leaf vertices {leaf_vertices}, farthest from its bone {:.1} cm",
        worst_leaf * 100.0
    );
    assert_eq!(leaf_vertices, rig.report.leaf_vertices);
    assert!(leaf_vertices > 0);
    assert!(
        worst_leaf <= 0.15,
        "leaves attach to a bone they hang from: {worst_leaf}"
    );
    // The cook binds the same way and gives a model.
    let source = PlantDynSource::new(
        "plants/static_shrub.gltf",
        PlantBindingSource::AutoRig { root: None },
        "shrub",
    );
    let cooked = cook_plant_dynamics(&source, mesh, SkeletonInput::AutoRig, None).expect("cooks");
    assert_eq!(cooked.model.binding.len(), mesh.positions.len());
    assert!(cooked.report.auto_rig.is_some());
    println!(
        "cooked: {} bones, first mode {:.2} Hz, band {:?}",
        cooked.report.bones, cooked.report.first_mode_hz, cooked.report.band
    );
}

#[test]
fn auto_rig_is_deterministic() {
    let file = load_plant_mesh(&fixture("static_shrub.gltf")).expect("loads");
    let export =
        PlantExportMesh::from_plant_mesh(&export_job("starter/plant_broadleaf.pgraph.ron", 7, 4).mesh);
    let run = |mesh: &PlantMeshInput, hints: Option<WindHints<'_>>| {
        let options = AutoRigOptions {
            hints,
            ..AutoRigOptions::default()
        };
        let rig = auto_rig_mesh(mesh, &options).expect("auto-rigs");
        let skeleton = explicit_skeleton(&rig.branches).expect("skeleton");
        let mut source = PlantDynSource::new("p.glb", PlantBindingSource::AutoRig { root: None }, "shrub");
        source.skeleton = skeleton.clone();
        let input = match hints {
            Some(h) => SkeletonInput::AutoRigHinted {
                wind: h.wind,
                wind_pivot: h.wind_pivot,
            },
            None => SkeletonInput::AutoRig,
        };
        let bytes = cook_plant_dynamics(&source, mesh, input, None)
            .expect("cooks")
            .model
            .to_bytes();
        (rig, skeleton, source.to_ron_string().expect("ron"), bytes)
    };
    let hints = WindHints {
        wind: &export.wind,
        wind_pivot: &export.wind_pivot,
    };
    for (label, mesh, h) in [
        ("static shrub", &file.mesh, None),
        ("plant export", &export.mesh, Some(hints)),
        ("plant export, geometry only", &export.mesh, None),
    ] {
        let a = run(mesh, h);
        let b = run(mesh, h);
        assert_eq!(a.0, b.0, "{label}: same mesh, same rig");
        assert_eq!(a.1, b.1, "{label}: same skeleton");
        assert_eq!(a.2, b.2, "{label}: same .plantdyn.ron text");
        assert_eq!(a.3, b.3, "{label}: same .plantdyn.bin bytes");
        let model = PlantDynamics::from_bytes(&a.3).expect("reads");
        println!("{label}: {} bones, {} bytes", model.bones.len(), a.3.len());
    }
}

#[test]
fn auto_rig_respects_budget() {
    let file = load_plant_mesh(&fixture("static_shrub.gltf")).expect("loads");
    let tree = export_job("starter/plant_broadleaf.pgraph.ron", 7, 6);
    let tree = PlantExportMesh::from_plant_mesh(&tree.mesh);
    for (label, mesh) in [("static shrub", &file.mesh), ("broadleaf export", &tree.mesh)] {
        for budget in [16u32, 64, 256] {
            let options = AutoRigOptions {
                bone_budget: budget,
                ..AutoRigOptions::default()
            };
            let rig = auto_rig_mesh(mesh, &options).expect("auto-rigs");
            let built = build_rig(&rig.branches, mesh, budget as usize).expect("rig");
            println!(
                "{label}, budget {budget}: {} bones in {} branches ({} long), {} segments before, {} pruned",
                built.bones.len(),
                rig.report.branches,
                rig.report.long_branches,
                rig.report.segments_before_budget,
                rig.report.pruned_branches
            );
            assert!(
                built.bones.len() <= budget as usize,
                "{label}: {} bones over {budget}",
                built.bones.len()
            );
            assert_eq!(built.bones.len(), rig.report.bones);
            assert!(
                rig.report.long_branches > 0,
                "{label}: the plant has branches longer than 1 m"
            );
            // Four segments per branch longer than 1 m.
            for (i, b) in rig.branches.branches.iter().enumerate() {
                let len: f64 = b.points.windows(2).map(|w| dist(w[0], w[1])).sum();
                if len > 1.0 {
                    assert!(
                        b.points.len() > 4,
                        "{label}, budget {budget}: branch {i} of {len:.2} m has {} segments",
                        b.points.len() - 1
                    );
                }
            }
            assert_eq!(built.binding.len(), mesh.positions.len(), "every vertex bound");
        }
    }
    let err = auto_rig_mesh(
        &file.mesh,
        &AutoRigOptions {
            bone_budget: 0,
            ..AutoRigOptions::default()
        },
    )
    .expect_err("a zero budget is refused");
    assert_eq!(err.code(), "plantdyn_cook_input");
}

#[test]
fn auto_rig_refuses_what_is_not_a_plant() {
    // Points only: nothing to rig.
    let points = PlantMeshInput {
        positions: vec![[0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]],
        indices: Vec::new(),
        leaf: Vec::new(),
    };
    let err = auto_rig_mesh(&points, &AutoRigOptions::default()).expect_err("no triangles");
    assert_eq!(err.code(), "foliage_no_rig");
    // A single flat card: leaves only, no stem.
    let card = PlantMeshInput {
        positions: vec![[0.0, 0.0, 0.0], [0.2, 0.0, 0.0], [0.2, 0.3, 0.0], [0.0, 0.3, 0.0]],
        indices: vec![0, 1, 2, 0, 2, 3],
        leaf: Vec::new(),
    };
    let err = auto_rig_mesh(&card, &AutoRigOptions::default()).expect_err("no woody body");
    assert_eq!(err.code(), "foliage_not_a_plant");
    assert!(matches!(err, PlantDynCookError::NotAPlant(_)));
    // A file that is not a glTF.
    let dir = regia_test_utils::unique_temp_dir("auto_rig_not_gltf");
    let path = dir.join("notes.glb");
    std::fs::write(&path, b"not a mesh").expect("write");
    let err = load_plant_mesh(&path).expect_err("not a glTF");
    assert_eq!(err.code(), "foliage_not_a_plant");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn presets_warn_outside_band() {
    // The full table of spec 141 § 9.2.
    let names: Vec<&str> = FOLIAGE_PRESETS.iter().map(|p| p.name).collect();
    for want in [
        "grass_clump",
        "reed",
        "fern",
        "shrub",
        "dense_shrub",
        "broadleaf_sapling",
        "broadleaf_tree",
        "conifer",
        "palm",
        "bamboo",
        "dead_tree",
        "crop",
    ] {
        assert!(names.contains(&want), "preset {want} missing: {names:?}");
    }
    for p in FOLIAGE_PRESETS {
        assert!(
            (0.03..=0.15).contains(&p.damping_ratio),
            "{}: field-measured damping",
            p.name
        );
        assert!(
            (0.5e9..=20e9).contains(&p.bending_modulus_pa),
            "{}: bending modulus",
            p.name
        );
        assert!((-1.0..=0.0).contains(&p.reconfiguration_exponent), "{}", p.name);
        assert!(p.height_range_m.0 < p.height_range_m.1, "{}", p.name);
        assert!(!p.resistance_class.is_empty() && !p.rustle_bank.is_empty() && !p.trample_class.is_empty());
    }
    // The cooked static shrub sits inside the shrub band; ten times stiffer joints leave it.
    let file = load_plant_mesh(&fixture("static_shrub.gltf")).expect("loads");
    let mut source = PlantDynSource::new(
        "plants/static_shrub.gltf",
        PlantBindingSource::AutoRig { root: None },
        "shrub",
    );
    let plain = cook_plant_dynamics(&source, &file.mesh, SkeletonInput::AutoRig, None).expect("cooks");
    let band = plain.report.band;
    println!(
        "shrub: first mode {:.3} Hz, band {:.3}-{:.3} Hz (cantilever {:.3} Hz) for {:.2} m, stem {:.1} mm",
        band.first_mode_hz,
        band.low_hz,
        band.high_hz,
        band.cantilever_hz,
        plain.report.height_m,
        plain.report.stem_diameter_m * 1e3
    );
    assert!(band.inside(), "the untuned shrub is in its band: {band:?}");
    assert!(plain.report.band_warning.is_none());
    let bones = plain.report.bones as u16;
    for (scale, side) in [(400.0f32, "above"), (0.0025, "below")] {
        source.overrides = vec![PlantBoneOverride {
            bones: (0..bones).collect(),
            stiffness_scale: scale,
            mass_scale: 1.0,
            damping_scale: 1.0,
            drag_scale: 1.0,
        }];
        let tuned = cook_plant_dynamics(&source, &file.mesh, SkeletonInput::AutoRig, None).expect("cooks");
        let warning = tuned
            .report
            .band_warning
            .clone()
            .expect("a tuned plant outside the band warns");
        println!("stiffness x{scale}: {warning}");
        assert!(!tuned.report.band.inside());
        assert!(warning.contains(side), "{warning}");
        assert!(warning.contains("shrub"), "{warning}");
    }
    // The band itself: d / h² scaling, a frequency inside and outside.
    let shrub = foliage_preset("shrub").expect("preset");
    let (lo1, c1, hi1) = shrub.first_mode_band_hz(1.0, 0.02);
    let (_, c2, _) = shrub.first_mode_band_hz(2.0, 0.02);
    let (_, c3, _) = shrub.first_mode_band_hz(1.0, 0.04);
    assert!((c1 / c2 - 4.0).abs() < 1e-9, "1 / h²");
    assert!((c3 / c1 - 2.0).abs() < 1e-9, "∝ d");
    assert!(lo1 < c1 && c1 < hi1);
    assert!(shrub.check_first_mode(1.0, 0.02, c1).warning("shrub").is_none());
    assert!(
        shrub
            .check_first_mode(1.0, 0.02, 0.5 * lo1)
            .warning("shrub")
            .is_some()
    );
    assert!(
        shrub
            .check_first_mode(1.0, 0.02, 2.0 * hi1)
            .warning("shrub")
            .is_some()
    );
}

#[test]
fn adopt_keeps_sway_until_written() {
    let file = load_plant_mesh(&fixture("static_shrub.gltf")).expect("loads");
    let dir = regia_test_utils::unique_temp_dir("plant_adopt");
    // A failed write: the output folder is a file. Nothing is written, and the caller gets an
    // error (so it keeps the material's sway).
    let blocker = dir.join("blocked");
    std::fs::write(&blocker, b"a file, not a folder").expect("write");
    let (ron, bin) = adopt_paths(&fixture("static_shrub.gltf"), Some(&blocker));
    let mut options = AdoptOptions::new("plants/static_shrub.gltf");
    options.sway = Some(SwayParams {
        stiffness: 0.03,
        height_m: 1.4,
    });
    let err = adopt_plant_files(&file.mesh, &options, &ron, &bin).expect_err("cannot write");
    assert_eq!(err.code(), "plantdyn_cook_write");
    assert!(!ron.exists() && !bin.exists());
    let leftovers: Vec<_> = std::fs::read_dir(&dir).expect("list").collect();
    assert_eq!(leftovers.len(), 1, "no temporary file left: {leftovers:?}");
    // A failed rig writes nothing either.
    let card = PlantMeshInput {
        positions: vec![[0.0, 0.0, 0.0], [0.2, 0.0, 0.0], [0.2, 0.3, 0.0], [0.0, 0.3, 0.0]],
        indices: vec![0, 1, 2, 0, 2, 3],
        leaf: Vec::new(),
    };
    let (ron2, bin2) = adopt_paths(&dir.join("card.glb"), None);
    let err =
        adopt_plant_files(&card, &AdoptOptions::new("card.glb"), &ron2, &bin2).expect_err("not a plant");
    assert_eq!(err.code(), "foliage_not_a_plant");
    assert!(!ron2.exists() && !bin2.exists());
    // A good adopt writes both files; the document re-cooks to the written bytes.
    let out = dir.join("out");
    let (ron, bin) = adopt_paths(&fixture("static_shrub.gltf"), Some(&out));
    assert!(ron.ends_with("static_shrub.plantdyn.ron") && bin.ends_with("static_shrub.plantdyn.bin"));
    let outcome = adopt_plant_files(&file.mesh, &options, &ron, &bin).expect("adopts");
    assert_eq!(outcome.written.as_ref(), Some(&(ron.clone(), bin.clone())));
    println!(
        "adopt: preset {} ({} candidates: {:?})",
        outcome.source.preset,
        outcome.candidates.len(),
        outcome
            .candidates
            .iter()
            .map(|c| format!(
                "{} {:.3} m vs {:.3} m",
                c.preset, c.tip_deflection_m, c.sway_offset_m
            ))
            .collect::<Vec<_>>()
    );
    assert!(!outcome.candidates.is_empty());
    assert_eq!(outcome.source.preset, outcome.candidates[0].preset);
    assert!(
        outcome.candidates.iter().all(|c| c.height_fits),
        "only presets whose height range holds 1.4 m"
    );
    let text = std::fs::read_to_string(&ron).expect("ron written");
    let doc = PlantDynSource::from_ron_str(&text).expect("a valid v1 document");
    assert_eq!(doc, outcome.source);
    assert!(
        !doc.skeleton.is_empty(),
        "the document carries the auto-rig's skeleton"
    );
    let bytes = std::fs::read(&bin).expect("bin written");
    assert_eq!(bytes, outcome.cook.model.to_bytes());
    let recook = cook_plant_dynamics(&doc, &file.mesh, SkeletonInput::AutoRig, None).expect("re-cooks");
    assert_eq!(
        recook.model.to_bytes(),
        bytes,
        "re-cooking the document gives the written model"
    );
    // A stiffer sway picks a stiffer preset than a soft one (or the same row).
    let pick = |stiffness: f32| {
        let mut o = AdoptOptions::new("plants/static_shrub.gltf");
        o.sway = Some(SwayParams {
            stiffness,
            height_m: 1.4,
        });
        let a = adopt_plant(&file.mesh, &o).expect("adopts");
        let tip = a.candidates[0].tip_deflection_m;
        (a.source.preset.clone(), tip)
    };
    let (soft, soft_tip) = pick(0.08);
    let (stiff, stiff_tip) = pick(0.005);
    println!("soft sway -> {soft} ({soft_tip:.3} m), stiff sway -> {stiff} ({stiff_tip:.3} m)");
    assert!(stiff_tip <= soft_tip, "a stiffer sway matches a stiffer preset");
    // A given preset is used as is; an unknown one is refused.
    let mut given = AdoptOptions::new("plants/static_shrub.gltf");
    given.preset = Some("dense_shrub".into());
    let a = adopt_plant(&file.mesh, &given).expect("adopts");
    assert_eq!(a.source.preset, "dense_shrub");
    assert!(a.candidates.is_empty());
    given.preset = Some("baobab".into());
    assert_eq!(
        adopt_plant(&file.mesh, &given).expect_err("unknown").code(),
        "foliage_unknown_preset"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Auto-rig plus cook time over the library (recorded, not asserted).
#[test]
fn auto_rig_and_cook_time_is_recorded() {
    let file = load_plant_mesh(&fixture("static_shrub.gltf")).expect("loads");
    let mut meshes: Vec<(String, PlantMeshInput)> = vec![("static shrub".into(), file.mesh)];
    meshes.extend(library().into_iter().map(|(n, e)| (n, e.mesh)));
    for (name, mesh) in &meshes {
        for budget in [64u32, 256] {
            let start = std::time::Instant::now();
            let rig = auto_rig_mesh(
                mesh,
                &AutoRigOptions {
                    bone_budget: budget,
                    ..AutoRigOptions::default()
                },
            )
            .expect("auto-rigs");
            let rigged = start.elapsed();
            let mut source =
                PlantDynSource::new("p.glb", PlantBindingSource::AutoRig { root: None }, "shrub");
            source.bone_budget = budget;
            let cook = cook_plant_dynamics(&source, mesh, SkeletonInput::AutoRig, None).expect("cooks");
            let total = start.elapsed();
            println!(
                "time: {name}, budget {budget}: {} vertices, {} bones; auto-rig {:.1} ms, auto-rig + cook {:.1} ms \
                 (debug or release as built)",
                mesh.positions.len(),
                rig.report.bones,
                rigged.as_secs_f64() * 1e3,
                total.as_secs_f64() * 1e3,
            );
            assert_eq!(cook.report.bones, rig.report.bones);
        }
    }
}

/// At a hinted fork whose fork ring is dominated by a limb's higher `_WIND.x` level, the shorter
/// lower-level trunk must still continue the main branch instead of losing to the longer limb.
#[test]
fn ff_hinted_fork_continues_along_lower_wind_level() {
    let mut mesh = PlantMeshInput::default();
    let mut wind: Vec<[f32; 4]> = Vec::new();
    let mut wind_pivot: Vec<[f32; 3]> = Vec::new();

    let add_tube = |mesh: &mut PlantMeshInput,
                    wind: &mut Vec<[f32; 4]>,
                    wind_pivot: &mut Vec<[f32; 3]>,
                    start: [f32; 3],
                    end: [f32; 3],
                    radius: f32,
                    rings: usize,
                    sides: usize,
                    level: f32,
                    base_ring_level: f32| {
        let dx = end[0] - start[0];
        let dy = end[1] - start[1];
        let dz = end[2] - start[2];
        let len = (dx * dx + dy * dy + dz * dz).sqrt();
        let dir = [dx / len, dy / len, dz / len];
        let up = if dir[1].abs() < 0.9 {
            [0.0, 1.0, 0.0]
        } else {
            [1.0, 0.0, 0.0]
        };
        let u = [
            dir[1] * up[2] - dir[2] * up[1],
            dir[2] * up[0] - dir[0] * up[2],
            dir[0] * up[1] - dir[1] * up[0],
        ];
        let ulen = (u[0] * u[0] + u[1] * u[1] + u[2] * u[2]).sqrt();
        let u = [u[0] / ulen, u[1] / ulen, u[2] / ulen];
        let v = [
            dir[1] * u[2] - dir[2] * u[1],
            dir[2] * u[0] - dir[0] * u[2],
            dir[0] * u[1] - dir[1] * u[0],
        ];
        let first = mesh.positions.len() as u32;
        for r in 0..=rings {
            let t = r as f32 / rings as f32;
            let c = [start[0] + dx * t, start[1] + dy * t, start[2] + dz * t];
            let lvl = if r == 0 { base_ring_level } else { level };
            for s in 0..sides {
                let a = std::f32::consts::TAU * s as f32 / sides as f32;
                let (ca, sa) = (a.cos() * radius, a.sin() * radius);
                mesh.positions.push([
                    c[0] + u[0] * ca + v[0] * sa,
                    c[1] + u[1] * ca + v[1] * sa,
                    c[2] + u[2] * ca + v[2] * sa,
                ]);
                wind.push([lvl, 0.0, 0.0, 0.0]);
                wind_pivot.push([start[0], start[1], start[2]]);
            }
        }
        for r in 0..rings as u32 {
            for s in 0..sides as u32 {
                let next = (s + 1) % sides as u32;
                let a = first + r * sides as u32 + s;
                let b = first + r * sides as u32 + next;
                let c = first + (r + 1) * sides as u32 + s;
                let d = first + (r + 1) * sides as u32 + next;
                mesh.indices.extend_from_slice(&[a, b, d, a, d, c]);
            }
        }
        first
    };

    // Lower trunk: y = 0..1.5, level 0, except the top ring at the fork carries level 1 so the
    // fork ring's dominant `_WIND.x` is 1 (as when a thick limb's base vertices dominate the ring).
    let lower = add_tube(
        &mut mesh,
        &mut wind,
        &mut wind_pivot,
        [0.0, 0.0, 0.0],
        [0.0, 1.5, 0.0],
        0.08,
        10,
        8,
        0.0,
        0.0,
    );
    // Label the fork-adjacent top rings of the lower trunk as level 1 to simulate limb-dominated fork ring.
    let lower_top = lower + 10 * 8;
    for idx in (lower + 8 * 8)..(lower + 11 * 8) {
        wind[idx as usize][0] = 1.0;
    }
    // Upper trunk: y = 1.5..3.5 (length 2 m, level 0).
    let upper = add_tube(
        &mut mesh,
        &mut wind,
        &mut wind_pivot,
        [0.0, 1.5, 0.0],
        [0.0, 3.5, 0.0],
        0.06,
        12,
        8,
        0.0,
        1.0,
    );
    // Longer lateral limb: (0, 1.5, 0) -> (3.6, 3.3, 0) (length ~4.0 m, level 1, dense 24 sides).
    let limb = add_tube(
        &mut mesh,
        &mut wind,
        &mut wind_pivot,
        [0.0, 1.5, 0.0],
        [3.6, 3.3, 0.0],
        0.07,
        24,
        24,
        1.0,
        1.0,
    );
    // Stitch lower trunk's top ring to both upper trunk's base ring and limb's base ring.
    for s in 0..8u32 {
        let next = (s + 1) % 8;
        mesh.indices.extend_from_slice(&[
            lower_top + s,
            lower_top + next,
            upper + next,
            lower_top + s,
            upper + next,
            upper + s,
        ]);
        let ls = s * 3;
        let ln = ((s + 1) % 8) * 3;
        mesh.indices.extend_from_slice(&[
            lower_top + s,
            lower_top + next,
            limb + ln,
            lower_top + s,
            limb + ln,
            limb + ls,
        ]);
    }

    let rig = auto_rig_mesh(
        &mesh,
        &AutoRigOptions {
            root: Some([0.0, 0.0, 0.0]),
            bone_budget: 32,
            hints: Some(WindHints {
                wind: &wind,
                wind_pivot: &wind_pivot,
            }),
        },
    )
    .expect("auto-rig hinted fork");

    let trunk = rig
        .branches
        .branches
        .iter()
        .find(|b| b.parent.is_none())
        .expect("root branch");
    let tip = *trunk.points.last().expect("trunk tip");
    assert!(
        tip[0].abs() < 0.4 && tip[1] > 3.0,
        "main branch must continue along the shorter level-0 trunk (tip near (0, 3.5, 0)), got {tip:?}"
    );
}
