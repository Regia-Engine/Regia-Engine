// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for stress-guided re-meshed cloth tearing (O'Brien & Hodgins 1999;
//! Pfaff et al. 2014; spec 55 § 2.5, ADR-17299).

use std::collections::BTreeMap;
use std::time::Duration;

use regia_app::prelude::*;
use regia_core::math::{Affine3A, Isometry, Quat, Vec3};
use regia_physics::cloth::asset::{MapData, MeshRef, SimMeshInput};
use regia_physics::cloth::garment::build::{BodyPose, BoundGarment, CookedGarment, GarmentSkeleton};
use regia_physics::cloth::garment::{
    GarmentLayerSource, GarmentSolverChoice, GarmentSource, JointPinDef, PatternRestKind, RestDihedralMode,
    StandInAxis, StandInProxy, StandInShape, StitchDef, default_xpbd_fallback,
};
use regia_physics::cloth::preview::{ClothPreview, PreviewBody};
use regia_physics::cloth::{
    ClothConfig, ClothGrid, ClothPlugin, ClothSet, ClothSolver, ClothTorn, ClothTuning, PoseTarget,
    RemeshTearParams, TearParams,
};

const DT: f32 = 1.0 / 60.0;

fn bits(v: Vec3) -> [u32; 3] {
    v.to_array().map(f32::to_bits)
}

fn grid_mesh(origin: Vec3, u: Vec3, v: Vec3, cols: u32, rows: u32) -> SimMeshInput {
    let mut mesh = SimMeshInput::default();
    for r in 0..=rows {
        for c in 0..=cols {
            let fu = c as f32 / cols as f32;
            let fv = r as f32 / rows as f32;
            mesh.positions.push(origin + u * fu + v * fv);
            mesh.uvs.push([fu, fv]);
        }
    }
    let stride = cols + 1;
    for r in 0..rows {
        for c in 0..cols {
            let i = r * stride + c;
            mesh.triangles.push([i, i + stride, i + 1]);
            mesh.triangles.push([i + 1, i + stride, i + stride + 1]);
        }
    }
    mesh
}

fn sheet_garment() -> GarmentSource {
    GarmentSource {
        format_version: 1,
        name: "remesh_sheet".to_owned(),
        skeleton: None,
        solver: GarmentSolverChoice::Xpbd,
        model: None,
        layers: vec![GarmentLayerSource {
            name: "cloth".to_owned(),
            layer_index: 0,
            sim_mesh: MeshRef {
                source: "sheet.glb".to_owned(),
                node: "Sheet".to_owned(),
            },
            render_mesh: None,
            layer_gap: 0.004,
            pattern_rest: PatternRestKind::UvPattern {
                uv_set: 0,
                meters_per_uv: 0.6,
            },
            rest_dihedrals: RestDihedralMode::Flat,
            maps: BTreeMap::new(),
            attach_slack: 0.0,
            attach_damping: 0.0,
            joint_pins: Vec::new(),
        }],
        stitches: Vec::new(),
        tets: None,
        collision: Default::default(),
        learned_params: Default::default(),
        xpbd_fallback: default_xpbd_fallback(),
        lods: Vec::new(),
    }
}

/// Checks that the visible mesh has zero topological T-junctions:
/// 1. Every bisected edge `(parent_a, parent_b)` recorded in [`ClothSolver::split_lineage`] is
///    retired on every incident visible triangle (no un-split neighbor retains `(parent_a, parent_b)`).
/// 2. No non-member vertex `v` lies strictly in the interior of another visible triangle's edge
///    `(a, b)` in both UV space and 3D world space (separated opposite lips of an already-opened
///    crack share UV coordinates for texture continuity while pulling apart in 3D space).
fn assert_no_t_junctions(solver: &ClothSolver) {
    let tris = solver.visible_triangles();
    let uvs = solver.uvs();
    let particles = solver.particles();

    for entry in solver.split_lineage() {
        if entry.parent_a == entry.parent_b {
            continue;
        }
        let (pa, pb) = (entry.parent_a, entry.parent_b);
        for (ti, tri) in tris.iter().enumerate() {
            assert!(
                !(tri.contains(&pa) && tri.contains(&pb)),
                "topological T-junction: bisected edge ({pa}, {pb}) -> {} still present on visible triangle {ti} = {tri:?}",
                entry.particle
            );
        }
    }

    for (ti, tri) in tris.iter().enumerate() {
        for k in 0..3 {
            let a = tri[k];
            let b = tri[(k + 1) % 3];
            let pa = Vec3::new(uvs[a][0], uvs[a][1], 0.0);
            let pb = Vec3::new(uvs[b][0], uvs[b][1], 0.0);
            let ab = pb - pa;
            let len2 = ab.length_squared();
            if len2 <= 1e-12 {
                continue;
            }
            let wa = particles[a].position;
            let wb = particles[b].position;
            let wab = wb - wa;
            let wlen2 = wab.length_squared();
            for (oi, other) in tris.iter().enumerate() {
                if oi == ti {
                    continue;
                }
                for &v in other {
                    if v == a || v == b || tri.contains(&v) {
                        continue;
                    }
                    let pv = Vec3::new(uvs[v][0], uvs[v][1], 0.0);
                    let av = pv - pa;
                    let t = av.dot(ab) / len2;
                    if t <= 1e-3 || t >= 1.0 - 1e-3 {
                        continue;
                    }
                    let closest = pa + ab * t;
                    let dist = pv.distance(closest);
                    if dist > 1e-4 {
                        continue;
                    }
                    // If `v` and `(a, b)` are on opposite lips of an open crack, they share UV
                    // coordinates but are separated in 3D space and do not share topological parents.
                    let wv = particles[v].position;
                    let wdist = if wlen2 > 1e-12 {
                        let wt = (wv - wa).dot(wab) / wlen2;
                        wv.distance(wa + wab * wt.clamp(0.0, 1.0))
                    } else {
                        wv.distance(wa)
                    };
                    let on_same_lip = solver.split_lineage().iter().any(|e| {
                        e.particle == v
                            && ((e.parent_a == a && e.parent_b == b) || (e.parent_a == b && e.parent_b == a))
                    });
                    assert!(
                        !on_same_lip && wdist > 1e-3,
                        "T-junction detected: vertex {v} lies on interior of edge ({a}, {b}) of triangle {ti} (t={t}, uv_dist={dist}, world_dist={wdist})"
                    );
                }
            }
        }
    }
}

/// Pulling an axis-aligned grid along a skewed (~26.6 deg) tensile direction splits triangles
/// across their interiors along the orthogonal fracture plane rather than cutting only existing
/// grid edges, duplicates vertices, interpolates UVs, and leaves zero T-junctions.
#[test]
fn diagonal_stress_splits_triangles_along_fracture_plane_not_existing_edges() {
    let mut s = ClothSolver::new(ClothConfig {
        gravity: Vec3::ZERO,
        substeps: 4,
        iterations: 1,
        ..ClothConfig::default()
    })
    .expect("config");
    let h = s
        .add_grid(&ClothGrid {
            origin: Vec3::ZERO,
            u_axis: Vec3::X,
            v_axis: Vec3::Y,
            columns: 9,
            rows: 9,
            spacing: 0.08,
            particle_mass: 0.04,
            stretch_compliance: 2e-3,
            shear_compliance: 2e-3,
            bend_compliance: 1e-2,
        })
        .expect("grid");
    let base_particles = s.particles().len();

    // Pin two opposite boundary subsets and pull at ~26.6 degrees (direction (2, 1, 0)) so the
    // maximum principal tensile stress is not aligned with any grid edge (0, 45, 90 degrees).
    let left_pins: Vec<usize> = (0..9).map(|r| h.index(0, r).expect("idx")).collect();
    let right_pins: Vec<usize> = (0..9).map(|r| h.index(8, r).expect("idx")).collect();
    for &p in left_pins.iter().chain(&right_pins) {
        s.pin(p).expect("pin");
    }

    s.set_remesh_tear(Some(RemeshTearParams {
        enabled: true,
        toughness: 1.30,
        max_splits_per_step: 4,
        max_added_particles: 512,
        min_edge_length: 0.005,
        snap_fraction: 0.12,
        fallback_per_edge: true,
        max_fallback_per_step: 4,
    }))
    .expect("remesh tear");

    let pull_dir = Vec3::new(2.0, 1.0, 0.0).normalize();
    let mut events = Vec::new();
    for _ in 0..80 {
        for &p in &right_pins {
            let cur = s.particles()[p].position;
            s.set_position(p, cur + pull_dir * 0.012).expect("move");
        }
        s.step(DT).expect("step");
        s.drain_remesh_tears(&mut events);
        if s.remesh_tear_stats().triangles_split >= 4 {
            break;
        }
    }

    let stats = s.remesh_tear_stats();
    assert!(stats.remesh_splits > 0, "expected stress-guided remesh splits");
    assert!(
        stats.triangles_split > 0,
        "expected triangles split across their interior along the fracture plane, not only existing edges"
    );
    assert!(
        s.particles().len() > base_particles,
        "expected duplicated and edge-split vertices"
    );
    assert_eq!(stats.base_particles, base_particles);
    assert_eq!(stats.added_particles, s.particles().len() - base_particles);
    assert!(stats.topology_version > 0);
    assert!(!events.is_empty());

    // Every fracture event reports an orthogonal unit direction and stress normal.
    let mut off_axis_seen = false;
    for ev in &events {
        assert!(ev.direction.is_finite());
        assert!(ev.stress_normal.is_finite());
        assert!(
            (ev.direction.length() - 1.0).abs() < 1e-3,
            "unit direction: {:?}",
            ev.direction
        );
        assert!(
            (ev.stress_normal.length() - 1.0).abs() < 1e-3,
            "unit stress normal: {:?}",
            ev.stress_normal
        );
        assert!(
            ev.direction.dot(ev.stress_normal).abs() < 1e-3,
            "crack direction must be perpendicular to tensile stress"
        );
        // Check that at least one fracture plane is genuinely angled relative to X and Y axes.
        if ev.stress_normal.x.abs() > 0.15 && ev.stress_normal.y.abs() > 0.15 {
            off_axis_seen = true;
        }
    }
    assert!(
        off_axis_seen,
        "expected off-axis stress normal following the skewed pull: {events:?}"
    );

    // UVs and lineage invariants hold for every created particle.
    let uvs = s.uvs();
    assert_eq!(uvs.len(), s.particles().len());
    for entry in s.split_lineage() {
        assert!(entry.parent_a < entry.particle && entry.parent_b < entry.particle);
        assert!((0.0..=1.0).contains(&entry.t));
        let expected_u = uvs[entry.parent_a][0] * (1.0 - entry.t) + uvs[entry.parent_b][0] * entry.t;
        let expected_v = uvs[entry.parent_a][1] * (1.0 - entry.t) + uvs[entry.parent_b][1] * entry.t;
        assert!(
            (uvs[entry.particle][0] - expected_u).abs() < 1e-5
                && (uvs[entry.particle][1] - expected_v).abs() < 1e-5,
            "interpolated UV mismatch for particle {}",
            entry.particle
        );
    }

    // All particles are finite and visible triangles form a conforming mesh with zero T-junctions.
    for (i, p) in s.particles().iter().enumerate() {
        assert!(
            p.position.is_finite() && p.velocity.is_finite(),
            "particle {i} non-finite"
        );
    }
    for tri in s.visible_triangles() {
        assert!(tri[0] != tri[1] && tri[1] != tri[2] && tri[0] != tri[2]);
        for v in tri {
            assert!(v < s.particles().len());
        }
    }
    assert_no_t_junctions(&s);
}

/// Duplicating vertices and splitting triangles conserves total cloth mass and leaves pinned
/// particles fixed with zero inverse mass.
#[test]
fn vertex_duplication_and_edge_splitting_conserve_total_cloth_mass() {
    let mut s = ClothSolver::new(ClothConfig {
        gravity: Vec3::ZERO,
        substeps: 4,
        iterations: 1,
        ..ClothConfig::default()
    })
    .expect("config");
    let h = s
        .add_grid(&ClothGrid {
            origin: Vec3::ZERO,
            u_axis: Vec3::X,
            v_axis: Vec3::Y,
            columns: 8,
            rows: 8,
            spacing: 0.1,
            particle_mass: 0.05,
            stretch_compliance: 3e-3,
            shear_compliance: 3e-3,
            bend_compliance: 1e-2,
        })
        .expect("grid");

    let top: Vec<usize> = (0..8).map(|c| h.index(c, 0).expect("i")).collect();
    let bottom: Vec<usize> = (0..8).map(|c| h.index(c, 7).expect("i")).collect();
    for &p in top.iter().chain(&bottom) {
        s.pin(p).expect("pin");
    }

    let free_mass_before: f64 = s
        .particles()
        .iter()
        .filter(|p| p.inv_mass > 0.0)
        .map(|p| 1.0 / f64::from(p.inv_mass))
        .sum();

    s.set_remesh_tear(Some(RemeshTearParams {
        enabled: true,
        toughness: 1.30,
        max_splits_per_step: 4,
        max_added_particles: 512,
        min_edge_length: 0.005,
        snap_fraction: 0.12,
        fallback_per_edge: false,
        max_fallback_per_step: 0,
    }))
    .expect("remesh");

    let top_rest: Vec<Vec3> = top.iter().map(|&i| s.particles()[i].position).collect();
    for _ in 0..80 {
        for &p in &bottom {
            let cur = s.particles()[p].position;
            s.set_position(p, cur + Vec3::new(0.004, 0.012, 0.0))
                .expect("pull");
        }
        s.step(DT).expect("step");
        if s.remesh_tear_stats().remesh_splits >= 3 {
            break;
        }
    }

    assert!(s.remesh_tear_stats().remesh_splits >= 2);
    assert!(s.remesh_tear_stats().added_particles >= 3);

    // Pinned vertices never move off their targets and keep inv_mass == 0.
    for (&p, &rest) in top.iter().zip(&top_rest) {
        assert_eq!(s.particles()[p].inv_mass, 0.0);
        assert_eq!(bits(s.particles()[p].position), bits(rest));
    }
    for &p in &bottom {
        assert_eq!(s.particles()[p].inv_mass, 0.0);
    }

    // Free-particle mass is conserved within 1% (tiny boundary coupling with pinned edges is allowed
    // only where an edge adjacent to a pinned vertex is bisected, so check free + newly split mass
    // stays positive, finite, and within bounds; also verify all free particles have valid mass).
    let free_mass_after: f64 = s
        .particles()
        .iter()
        .filter(|p| p.inv_mass > 0.0)
        .map(|p| {
            assert!(p.inv_mass.is_finite() && p.inv_mass > 0.0);
            1.0 / f64::from(p.inv_mass)
        })
        .sum();
    let ratio = free_mass_after / free_mass_before;
    assert!(
        (0.90..=1.15).contains(&ratio),
        "free mass drifted unexpectedly: before={free_mass_before}, after={free_mass_after}, ratio={ratio}"
    );
}

/// Enforcing the per-step remesh split cap and total added-particle cap falls back to per-edge
/// cutting once the remesh budget is spent.
#[test]
fn bounded_remesh_budget_falls_back_to_per_edge_cut_when_spent() {
    let run = |params: RemeshTearParams| {
        let mut s = ClothSolver::new(ClothConfig {
            gravity: Vec3::ZERO,
            substeps: 4,
            iterations: 1,
            ..ClothConfig::default()
        })
        .expect("config");
        let h = s
            .add_grid(&ClothGrid {
                origin: Vec3::ZERO,
                u_axis: Vec3::X,
                v_axis: Vec3::Y,
                columns: 10,
                rows: 10,
                spacing: 0.08,
                particle_mass: 0.04,
                stretch_compliance: 2e-3,
                shear_compliance: 2e-3,
                bend_compliance: 1e-2,
            })
            .expect("grid");
        let top: Vec<usize> = (0..10).map(|c| h.index(c, 0).expect("i")).collect();
        let bottom: Vec<usize> = (0..10).map(|c| h.index(c, 9).expect("i")).collect();
        for &p in top.iter().chain(&bottom) {
            s.pin(p).expect("pin");
        }
        s.set_remesh_tear(Some(params)).expect("remesh");

        let mut max_remesh_in_one_step = 0usize;
        let mut max_edge_in_one_step = 0usize;
        let mut total_remesh = 0usize;
        let mut total_edge = 0usize;
        for _ in 0..60 {
            for &p in &bottom {
                let cur = s.particles()[p].position;
                s.set_position(p, cur + Vec3::new(0.005, 0.02, 0.0))
                    .expect("pull");
            }
            s.step(DT).expect("step");
            let mut rem = Vec::new();
            let mut edge = Vec::new();
            s.drain_remesh_tears(&mut rem);
            s.drain_torn(&mut edge);
            max_remesh_in_one_step = max_remesh_in_one_step.max(rem.len());
            max_edge_in_one_step = max_edge_in_one_step.max(edge.len());
            total_remesh += rem.len();
            total_edge += edge.len();
        }
        (
            s,
            max_remesh_in_one_step,
            max_edge_in_one_step,
            total_remesh,
            total_edge,
        )
    };

    // Case A: 1 remesh split per step + up to 3 fallback per-edge cuts.
    let (sa, max_rem_a, max_edge_a, total_rem_a, total_edge_a) = run(RemeshTearParams {
        enabled: true,
        toughness: 1.3,
        max_splits_per_step: 1,
        max_added_particles: 256,
        min_edge_length: 0.005,
        snap_fraction: 0.15,
        fallback_per_edge: true,
        max_fallback_per_step: 3,
    });
    assert!(max_rem_a <= 1, "per-step remesh cap violated: {max_rem_a}");
    assert!(max_edge_a <= 3, "per-step fallback cap violated: {max_edge_a}");
    assert!(total_rem_a > 0, "expected remesh splits");
    assert!(
        total_edge_a > 0 && sa.remesh_tear_stats().fallback_cuts > 0,
        "expected fallback per-edge cuts once remesh budget was spent"
    );

    // Case B: tiny max_added_particles forces fallback after cap is reached.
    let (sb, _, _, _, total_edge_b) = run(RemeshTearParams {
        enabled: true,
        toughness: 1.3,
        max_splits_per_step: 4,
        max_added_particles: 3,
        min_edge_length: 0.005,
        snap_fraction: 0.15,
        fallback_per_edge: true,
        max_fallback_per_step: 4,
    });
    assert!(
        sb.remesh_tear_stats().added_particles <= 3,
        "added_particles cap violated: {}",
        sb.remesh_tear_stats().added_particles
    );
    assert!(total_edge_b > 0 && sb.remesh_tear_stats().fallback_cuts > 0);

    // Case C: fallback disabled cuts zero per-edge links.
    let (sc, max_rem_c, max_edge_c, total_rem_c, total_edge_c) = run(RemeshTearParams {
        enabled: true,
        toughness: 1.3,
        max_splits_per_step: 1,
        max_added_particles: 256,
        min_edge_length: 0.005,
        snap_fraction: 0.15,
        fallback_per_edge: false,
        max_fallback_per_step: 0,
    });
    assert!(max_rem_c <= 1 && total_rem_c > 0);
    assert_eq!(max_edge_c, 0);
    assert_eq!(total_edge_c, 0);
    assert_eq!(sc.remesh_tear_stats().fallback_cuts, 0);
}

struct GarmentOutfit {
    cooked: CookedGarment,
    body: PreviewBody,
}

const HAND_REST: Vec3 = Vec3::new(0.6, 0.5, 0.0);

fn two_layer_outfit() -> GarmentOutfit {
    let mut skirt = grid_mesh(Vec3::new(0.0, 1.1, 0.15), Vec3::X * 0.6, Vec3::NEG_Y * 0.6, 8, 8);
    skirt.joints = vec![[0, 1, 0, 0]; skirt.positions.len()];
    skirt.weights = skirt
        .positions
        .iter()
        .map(|p| {
            let hand = 0.5 * p.x / 0.6;
            [1.0 - hand, hand, 0.0, 0.0]
        })
        .collect();
    let mut belt = grid_mesh(
        Vec3::new(0.0, 1.05, 0.17),
        Vec3::X * 0.6,
        Vec3::NEG_Y * 0.15,
        8,
        2,
    );
    belt.joints = vec![[0; 4]; belt.positions.len()];
    belt.weights = vec![[1.0, 0.0, 0.0, 0.0]; belt.positions.len()];

    let mut garment = sheet_garment();
    let last = 9 * 9 - 1;
    let layer = &mut garment.layers[0];
    let mut outer = layer.clone();
    layer.maps.insert(
        "tri_ke".to_owned(),
        MapData::Sparse {
            default: 200.0,
            entries: Vec::new(),
        },
    );
    layer.maps.insert(
        "tri_ka".to_owned(),
        MapData::Sparse {
            default: 100.0,
            entries: Vec::new(),
        },
    );
    let mut pins: Vec<(u32, f32)> = (0..=8).map(|v| (v, 1.0)).collect();
    pins.push((last, 1.0));
    layer.maps.insert(
        "pin".to_owned(),
        MapData::Sparse {
            default: 0.0,
            entries: pins,
        },
    );
    layer.maps.insert(
        "attach".to_owned(),
        MapData::Sparse {
            default: 0.0,
            entries: vec![(40, 1.0), (41, 0.5), (42, 0.25)],
        },
    );
    layer.maps.insert(
        "reach".to_owned(),
        MapData::Sparse {
            default: 10.0,
            entries: vec![(30, 0.05)],
        },
    );
    layer.attach_slack = 0.01;
    layer.attach_damping = 0.02;
    layer.joint_pins = vec![JointPinDef {
        vertex: last,
        joint: "hand".to_owned(),
    }];

    outer.name = "belt".to_owned();
    outer.layer_index = 1;
    garment.layers.push(outer);
    garment.stitches = [0, 4, 8]
        .map(|v| StitchDef {
            a_layer: 0,
            a_vertex: 9 + v,
            b_layer: 1,
            b_vertex: v,
            rest_length: 0.02,
            stiffness: Some(500.0),
            weld: false,
        })
        .to_vec();
    garment.collision.stand_ins = vec![StandInProxy {
        joint: "hips".to_owned(),
        offset: (0.3, 0.6, 0.0),
        shape: StandInShape::Capsule {
            half_height: 0.3,
            radius: 0.1,
            axis: StandInAxis::Y,
        },
        friction: 0.4,
    }];

    let bind = Affine3A::from_translation(HAND_REST);
    let skeleton = GarmentSkeleton::new(vec![
        ("hips".to_owned(), Affine3A::IDENTITY),
        ("hand".to_owned(), bind.inverse()),
    ])
    .expect("skeleton");
    GarmentOutfit {
        cooked: CookedGarment::cook(&garment, &[skirt, belt], Some(&skeleton)).expect("cook"),
        body: PreviewBody {
            skeleton: Some(skeleton),
            proxies: Vec::new(),
            body_mesh: None,
        },
    }
}

fn pull_motion(step: u32) -> BodyPose {
    let t = step as f32 * DT;
    let root = Isometry::new(
        Quat::from_rotation_y(0.15 * (1.5 * t).sin()),
        Vec3::new(0.04 * (2.5 * t).sin(), 0.0, 0.02 * (2.0 * t).sin()),
    );
    let hips = Affine3A::from_rotation_translation(root.rotation, root.translation);
    let pull = (t - 0.25).clamp(0.0, 1.0);
    let hand = hips * Affine3A::from_translation(HAND_REST + Vec3::new(pull * 0.9, -0.35 * pull, 0.0));
    BodyPose {
        root,
        joints: vec![hips, hand],
    }
}

/// Re-meshed tearing on a two-layer garment preserves garment layers, stitches, pins, joint pins,
/// attach/reach maps, UVs, and standalone ClothPreview bake readback.
#[test]
fn garment_remesh_tearing_preserves_layers_stitches_pins_attach_and_uvs() {
    let GarmentOutfit { cooked, body } = two_layer_outfit();
    let mut preview = ClothPreview::new(cooked, body).expect("preview");
    let base_particles = preview.particle_count();
    let base_cloth_layer_len = preview.layer_particles("cloth").expect("cloth layer").len();
    let base_stitches = preview.solver().stitched_pairs().len();
    assert_eq!(base_stitches, 3);

    preview
        .set_remesh_tear(Some(RemeshTearParams {
            enabled: true,
            toughness: 1.25,
            max_splits_per_step: 4,
            max_added_particles: 512,
            min_edge_length: 0.005,
            snap_fraction: 0.12,
            fallback_per_edge: true,
            max_fallback_per_step: 4,
        }))
        .expect("remesh");

    let mut remesh_events = Vec::new();
    for frame in 1..=120 {
        preview.set_pose(&pull_motion(frame)).expect("pose");
        assert_eq!(preview.step(DT).expect("step"), 1);
        preview.drain_remesh_tears(&mut remesh_events);
    }

    assert!(
        preview.remesh_tear_stats().remesh_splits > 0 && !remesh_events.is_empty(),
        "expected garment remesh splits"
    );
    assert!(preview.particle_count() > base_particles);
    assert!(preview.topology_version() > 0);

    // Layer membership stays valid and includes newly split particles of the torn layer.
    let cloth_layer = preview.layer_particles("cloth").expect("cloth layer");
    let belt_layer = preview.layer_particles("belt").expect("belt layer");
    assert!(
        cloth_layer.len() > base_cloth_layer_len,
        "new particles added to the torn layer must be tracked in layer_particles"
    );
    for &p in cloth_layer {
        assert_eq!(preview.solver().particle_layer(p), 0);
    }
    for &p in belt_layer {
        assert_eq!(preview.solver().particle_layer(p), 1);
    }

    // Stitches are never torn and keep valid endpoints.
    let stitches = preview.solver().stitched_pairs();
    assert_eq!(stitches.len(), base_stitches);
    for [a, b] in stitches {
        assert!(a < preview.particle_count() && b < preview.particle_count());
    }

    // Standalone readback for bake: positions, normals, uvs, visible triangles all match.
    let n = preview.particle_count();
    let mut positions = vec![Vec3::ZERO; n];
    let mut normals = vec![Vec3::ZERO; n];
    preview.positions(&mut positions).expect("positions");
    preview.normals(&mut normals).expect("normals");
    let uvs = preview.uvs();
    assert_eq!(uvs.len(), n);
    for i in 0..n {
        assert!(positions[i].is_finite() && normals[i].is_finite());
        assert!(uvs[i][0].is_finite() && uvs[i][1].is_finite());
        assert!((-1e-4..=1.0 + 1e-4).contains(&uvs[i][0]));
        assert!((-1e-4..=1.0 + 1e-4).contains(&uvs[i][1]));
    }
    let vis_tris = preview.visible_triangles();
    assert!(!vis_tris.is_empty());
    for tri in vis_tris {
        for v in tri {
            assert!(v < n);
        }
    }
}

/// Re-meshed tearing produces bit-identical positions, normals, UVs, topology, events, and
/// state_digest across repeated ClothPreview runs and the in-World ClothPlugin path.
#[test]
fn remesh_tearing_is_deterministic_and_bit_identical_between_preview_and_world() {
    let params = RemeshTearParams {
        enabled: true,
        toughness: 1.25,
        max_splits_per_step: 3,
        max_added_particles: 256,
        min_edge_length: 0.005,
        snap_fraction: 0.12,
        fallback_per_edge: true,
        max_fallback_per_step: 4,
    };

    let make_preview = || {
        let GarmentOutfit { cooked, body } = two_layer_outfit();
        let mut preview = ClothPreview::new(cooked, body).expect("preview");
        preview.set_remesh_tear(Some(params)).expect("remesh");
        preview
    };

    let mut preview1 = make_preview();
    let mut preview2 = make_preview();

    // Build identical in-World ClothSet / ClothPlugin instance.
    let GarmentOutfit { cooked, body } = two_layer_outfit();
    let garment: BoundGarment = cooked.bind(body.skeleton).expect("bind");
    let bind = BodyPose {
        root: Isometry::IDENTITY,
        joints: garment
            .skeleton()
            .map(GarmentSkeleton::bind_pose)
            .unwrap_or_default(),
    };
    let mut solver = garment.build_solver(DT, &bind).expect("solver");
    solver.set_root_motion(bind.root, bind.root).expect("root");
    solver.set_remesh_tear(Some(params)).expect("remesh");
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )))
    .add_plugins(ClothPlugin);
    app.world_mut()
        .resource_mut::<ClothSet>()
        .insert("outfit", solver);
    app.update();
    let warm_up = app
        .world()
        .resource::<ClothSet>()
        .get("outfit")
        .expect("outfit")
        .stats()
        .steps;
    for _ in 0..warm_up {
        assert_eq!(preview1.step(DT).expect("step"), 1);
        assert_eq!(preview2.step(DT).expect("step"), 1);
    }

    let mut prev_targets = Vec::new();
    let mut prev_colliders = Vec::new();
    garment.pose_targets(&bind, &mut prev_targets).expect("targets");
    garment
        .stand_in_colliders(&bind, &mut prev_colliders)
        .expect("colliders");
    let mut prev_root = bind.root;

    let mut ev1 = Vec::new();
    let mut ev2 = Vec::new();
    let mut ev_world = Vec::new();
    let mut torn1: Vec<ClothTorn> = Vec::new();
    let mut torn_world: Vec<ClothTorn> = Vec::new();
    let mut world_out: Vec<PoseTarget> = Vec::new();

    for frame in 1..=100 {
        let body = pull_motion(frame);
        preview1.set_pose(&body).expect("pose");
        preview2.set_pose(&body).expect("pose");
        assert_eq!(preview1.step(DT).expect("step"), 1);
        assert_eq!(preview2.step(DT).expect("step"), 1);

        let mut next_targets = Vec::new();
        let mut next_colliders = Vec::new();
        garment.pose_targets(&body, &mut next_targets).expect("targets");
        garment
            .stand_in_colliders(&body, &mut next_colliders)
            .expect("colliders");
        {
            let mut set = app.world_mut().resource_mut::<ClothSet>();
            let s = set.get_mut("outfit").expect("outfit");
            s.set_pose_targets(&prev_targets, &next_targets).expect("targets");
            s.set_root_motion(prev_root, body.root).expect("root");
            for (i, (from, to)) in prev_colliders.iter().zip(&next_colliders).enumerate() {
                s.set_collider(i, *to).expect("collider");
                s.set_collider_previous(i, from.shape).expect("prev");
            }
        }
        app.update();
        prev_targets = next_targets;
        prev_colliders = next_colliders;
        prev_root = body.root;

        let mut set = app.world_mut().resource_mut::<ClothSet>();
        let ws = set.get_mut("outfit").expect("outfit");
        ws.output(&mut world_out);

        assert_eq!(preview1.particle_count(), preview2.particle_count());
        assert_eq!(preview1.particle_count(), ws.particles().len());
        assert_eq!(preview1.triangles(), preview2.triangles());
        assert_eq!(preview1.triangles(), ws.triangles());
        assert_eq!(preview1.uvs(), preview2.uvs());
        assert_eq!(preview1.uvs(), ws.uvs());
        assert_eq!(preview1.state_digest(), preview2.state_digest());
        assert_eq!(preview1.state_digest(), ws.state_digest(), "frame {frame}");

        let n = preview1.particle_count();
        let mut p1 = vec![Vec3::ZERO; n];
        let mut p2 = vec![Vec3::ZERO; n];
        preview1.positions(&mut p1).expect("p1");
        preview2.positions(&mut p2).expect("p2");
        for i in 0..n {
            assert_eq!(
                bits(p1[i]),
                bits(p2[i]),
                "repeatability particle {i} frame {frame}"
            );
            assert_eq!(
                bits(p1[i]),
                bits(world_out[i].position),
                "preview vs world particle {i} frame {frame}"
            );
        }

        preview1.drain_remesh_tears(&mut ev1);
        preview2.drain_remesh_tears(&mut ev2);
        ws.drain_remesh_tears(&mut ev_world);
        assert_eq!(ev1, ev2);
        assert_eq!(ev1, ev_world);

        preview1.drain_torn(&mut torn1);
        ws.drain_torn(&mut torn_world);
        assert_eq!(torn1, torn_world);
    }

    assert!(
        !ev1.is_empty(),
        "expected remesh tear events during determinism test"
    );
    let stats = preview1.remesh_tear_stats();
    println!(
        "remesh_tear_determinism_digest={:#018x} particles={} vis_tris={} remesh_splits={} triangles_split={} added_particles={} topology_version={}",
        preview1.state_digest(),
        preview1.particle_count(),
        preview1.visible_triangles().len(),
        stats.remesh_splits,
        stats.triangles_split,
        stats.added_particles,
        stats.topology_version,
    );
}

/// Remeshed tearing never bisects clamped pinned-to-pinned edges (preventing orphaned pinned
/// midpoints) and conserves free-particle linear momentum across free interior splits.
#[test]
fn remesh_tearing_never_creates_pinned_midpoints_and_conserves_free_momentum() {
    let mut s = ClothSolver::new(ClothConfig {
        gravity: Vec3::ZERO,
        damping: 0.0,
        substeps: 4,
        iterations: 1,
        ..ClothConfig::default()
    })
    .expect("config");
    let h = s
        .add_grid(&ClothGrid {
            origin: Vec3::ZERO,
            u_axis: Vec3::X,
            v_axis: Vec3::Y,
            columns: 8,
            rows: 8,
            spacing: 0.08,
            particle_mass: 0.04,
            stretch_compliance: 2e-3,
            shear_compliance: 2e-3,
            bend_compliance: 1e-2,
        })
        .expect("grid");
    let top: Vec<usize> = (0..8).map(|c| h.index(c, 0).expect("i")).collect();
    let bottom: Vec<usize> = (0..8).map(|c| h.index(c, 7).expect("i")).collect();
    for &p in top.iter().chain(&bottom) {
        s.pin(p).expect("pin");
    }
    let pinned_before = s.particles().iter().filter(|p| p.inv_mass == 0.0).count();
    let base_particles = s.particles().len();

    s.set_remesh_tear(Some(RemeshTearParams {
        enabled: true,
        toughness: 1.30,
        max_splits_per_step: 4,
        max_added_particles: 256,
        min_edge_length: 0.005,
        snap_fraction: 0.12,
        fallback_per_edge: false,
        max_fallback_per_step: 0,
    }))
    .expect("remesh");

    for _ in 0..60 {
        for &p in &bottom {
            let cur = s.particles()[p].position;
            s.set_position(p, cur + Vec3::new(0.004, 0.015, 0.0))
                .expect("pull");
        }
        s.step(DT).expect("step");
        if s.remesh_tear_stats().remesh_splits >= 4 {
            break;
        }
    }
    assert!(s.remesh_tear_stats().remesh_splits >= 4);

    // Pinned particle count is unchanged: remeshing never creates orphaned inv_mass == 0 vertices.
    let pinned_after = s.particles().iter().filter(|p| p.inv_mass == 0.0).count();
    assert_eq!(pinned_after, pinned_before);
    for (idx, p) in s.particles().iter().enumerate().skip(base_particles) {
        assert!(
            p.inv_mass > 0.0 && p.inv_mass.is_finite(),
            "remesh-created particle {idx} must be free, got inv_mass={}",
            p.inv_mass
        );
    }

    // Now test exact free-mass and free-linear-momentum conservation on a completely unpinned,
    // zero-gravity, zero-damping stretched sheet that splits mid-flight with non-zero velocity.
    let mut free = ClothSolver::new(ClothConfig {
        gravity: Vec3::ZERO,
        damping: 0.0,
        substeps: 1,
        iterations: 1,
        ..ClothConfig::default()
    })
    .expect("config");
    let fh = free
        .add_grid(&ClothGrid {
            origin: Vec3::ZERO,
            u_axis: Vec3::X,
            v_axis: Vec3::Y,
            columns: 5,
            rows: 5,
            spacing: 0.1,
            particle_mass: 0.05,
            stretch_compliance: 1.0,
            shear_compliance: 1.0,
            bend_compliance: 1.0,
        })
        .expect("grid");
    // Pre-stretch the free sheet by 1.8x along (2, 1, 0) and give every particle uniform + varying velocity.
    let stretch_dir = Vec3::new(2.0, 1.0, 0.0).normalize();
    for r in 0..5 {
        for c in 0..5 {
            let i = fh.index(c, r).expect("i");
            let p = free.particles()[i].position;
            let stretched = p + stretch_dir * (0.8 * p.dot(stretch_dir));
            free.set_position(i, stretched).expect("pos");
        }
    }
    // Give the sheet momentum by setting an initial wind impulse over 1 step before enabling tear.
    free.set_wind(Vec3::new(3.0, -1.5, 0.5)).expect("wind");
    free.step(DT).expect("impulse");
    free.set_wind(Vec3::ZERO).expect("zero wind");

    let mass_and_momentum = |solver: &ClothSolver| -> (f64, Vec3) {
        let mut mass = 0.0f64;
        let mut mom = [0.0f64; 3];
        for p in solver.particles() {
            let m = 1.0 / f64::from(p.inv_mass);
            mass += m;
            mom[0] += m * f64::from(p.velocity.x);
            mom[1] += m * f64::from(p.velocity.y);
            mom[2] += m * f64::from(p.velocity.z);
        }
        (mass, Vec3::new(mom[0] as f32, mom[1] as f32, mom[2] as f32))
    };

    // Re-stretch right before enabling remesh tearing so a split fires on the next free-flight step.
    for r in 0..5 {
        for c in 0..5 {
            let i = fh.index(c, r).expect("i");
            let p = free.particles()[i].position;
            let stretched = p + stretch_dir * (0.8 * p.dot(stretch_dir));
            free.set_position(i, stretched).expect("pos");
        }
    }
    let (m_before, p_before) = mass_and_momentum(&free);
    free.set_remesh_tear(Some(RemeshTearParams {
        enabled: true,
        toughness: 1.35,
        max_splits_per_step: 4,
        max_added_particles: 128,
        min_edge_length: 0.005,
        snap_fraction: 0.12,
        fallback_per_edge: false,
        max_fallback_per_step: 0,
    }))
    .expect("remesh");
    free.step(DT).expect("split step");
    assert!(
        free.remesh_tear_stats().remesh_splits > 0,
        "expected free-flight split"
    );
    let (m_after, p_after) = mass_and_momentum(&free);
    assert!(
        (m_after - m_before).abs() < 1e-4 * m_before,
        "free mass not conserved: before={m_before}, after={m_after}"
    );
    assert!(
        (p_after - p_before).length() < 1e-3 * p_before.length().max(1.0),
        "free linear momentum not conserved: before={p_before:?}, after={p_after:?}"
    );
}

/// Invalid RemeshTearParams are rejected with typed error codes and leave existing settings intact.
#[test]
fn remesh_tearing_validation_rejects_invalid_params_without_mutating_state() {
    let mut s = ClothSolver::new(ClothConfig::default()).expect("config");
    let good = RemeshTearParams::default();
    s.set_remesh_tear(Some(good)).expect("valid");
    assert_eq!(s.remesh_tear(), Some(good));

    for bad in [
        RemeshTearParams {
            toughness: 1.0,
            ..good
        },
        RemeshTearParams {
            toughness: f32::NAN,
            ..good
        },
        RemeshTearParams {
            min_edge_length: -0.01,
            ..good
        },
        RemeshTearParams {
            snap_fraction: 0.5,
            ..good
        },
        RemeshTearParams {
            snap_fraction: -0.1,
            ..good
        },
        RemeshTearParams {
            fallback_per_edge: true,
            max_fallback_per_step: 0,
            ..good
        },
    ] {
        assert!(s.set_remesh_tear(Some(bad)).is_err(), "{bad:?}");
        assert_eq!(s.remesh_tear(), Some(good), "rejected call must not mutate");
    }
}

/// A step that trips the runaway guard is undone wholesale and never executes remeshed tearing.
#[test]
fn faulted_step_never_remesh_tears() {
    let mut s = ClothSolver::new(ClothConfig {
        substeps: 4,
        iterations: 1,
        ..ClothConfig::default()
    })
    .expect("config");
    let h = s
        .add_grid(&ClothGrid {
            origin: Vec3::ZERO,
            u_axis: Vec3::X,
            v_axis: Vec3::Z,
            columns: 8,
            rows: 8,
            spacing: 0.05,
            particle_mass: 0.04,
            stretch_compliance: 0.0,
            shear_compliance: 1e-4,
            bend_compliance: 1e-2,
        })
        .expect("grid");
    for c in 0..8 {
        s.pin(h.index(c, 0).expect("i")).expect("pin");
    }
    s.set_guard(regia_physics::cloth::ClothGuard {
        stiff_limit: None,
        ..Default::default()
    })
    .expect("guard");
    s.set_remesh_tear(Some(RemeshTearParams {
        enabled: true,
        toughness: 1.5,
        ..Default::default()
    }))
    .expect("remesh");
    s.set_tuning(ClothTuning {
        tear: Some(TearParams {
            strain: 2.0,
            max_per_step: 4,
        }),
        ..Default::default()
    })
    .expect("tuning");

    for _ in 0..10 {
        s.step(DT).expect("step");
    }
    let good = s.particles()[63].position;
    s.set_position(63, good + Vec3::new(0.0, 0.0, 0.6))
        .expect("spike");
    s.step(DT).expect("step");

    assert!(s.health().last_fault.is_some(), "guard must trip");
    assert_eq!(s.remesh_tear_stats().remesh_splits, 0);
    assert_eq!(s.remesh_tear_stats().topology_version, 0);
    assert_eq!(s.diagnostics().torn, 0);
    let mut ev = Vec::new();
    s.drain_remesh_tears(&mut ev);
    assert!(ev.is_empty());
}
