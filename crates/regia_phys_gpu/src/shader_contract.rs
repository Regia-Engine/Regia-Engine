// SPDX-License-Identifier: MPL-2.0
//! Layout check of every uniform and storage struct the crate's shaders bind against the Rust type
//! that fills it (the struct ratchet of ADR-3002, over this crate's modules).
//!
//! `xtask` checks the same structs in its cross-crate ratchet, with partial rows where a Rust array
//! stands for several WGSL members. The rows here name every member, array elements included.

use regia_render::{ContractRow, contract_row, ratchet_sources};

use crate::broadphase::static_bvh::{GpuStaticBvhNode, GpuStaticProxy};
use crate::coupling::GpuObstacleUpload;
use crate::layout::{GpuAabb, GpuDynamics, GpuSleep};
use crate::narrow_solve::{GpuContactManifold, GpuImpulseRecord, GpuStaticPrim};
use crate::queries::{GpuOverlapQuery, GpuQueryBody, GpuRayHit, GpuRayQuery, GpuShapeCastQuery};
use crate::uniforms::{
    BroadphaseUniform, IntegrateUniform, NarrowSolveUniform, ObstacleUploadParams, PackBodiesParams,
    PassValueUniform, QueryParams, SleepUniform, SortUniform,
};

const SOURCES: &[(&str, &str)] = &[
    ("coupling_upload.wgsl", include_str!("coupling_upload.wgsl")),
    ("integrate.wgsl", include_str!("integrate.wgsl")),
    ("sleep.wgsl", include_str!("sleep.wgsl")),
    (
        "broadphase_morton.wgsl",
        include_str!("broadphase/broadphase_morton.wgsl"),
    ),
    (
        "broadphase_sort.wgsl",
        include_str!("broadphase/broadphase_sort.wgsl"),
    ),
    (
        "broadphase_static.wgsl",
        include_str!("broadphase/broadphase_static.wgsl"),
    ),
    (
        "broadphase_traverse.wgsl",
        include_str!("broadphase/broadphase_traverse.wgsl"),
    ),
    (
        "broadphase_tree.wgsl",
        include_str!("broadphase/broadphase_tree.wgsl"),
    ),
    ("color_ctrl.wgsl", include_str!("narrow_solve/color_ctrl.wgsl")),
    ("color_work.wgsl", include_str!("narrow_solve/color_work.wgsl")),
    (
        "emit_impulses.wgsl",
        include_str!("narrow_solve/emit_impulses.wgsl"),
    ),
    (
        "init_manifolds.wgsl",
        include_str!("narrow_solve/init_manifolds.wgsl"),
    ),
    (
        "narrow_convex.wgsl",
        include_str!("narrow_solve/narrow_convex.wgsl"),
    ),
    ("narrow_dyn.wgsl", include_str!("narrow_solve/narrow_dyn.wgsl")),
    (
        "narrow_filter_static_convex.wgsl",
        include_str!("narrow_solve/narrow_filter_static_convex.wgsl"),
    ),
    (
        "narrow_prepare.wgsl",
        include_str!("narrow_solve/narrow_prepare.wgsl"),
    ),
    (
        "narrow_static.wgsl",
        include_str!("narrow_solve/narrow_static.wgsl"),
    ),
    (
        "narrow_static_convex.wgsl",
        include_str!("narrow_solve/narrow_static_convex.wgsl"),
    ),
    ("post_solve.wgsl", include_str!("narrow_solve/post_solve.wgsl")),
    (
        "snapshot_vel.wgsl",
        include_str!("narrow_solve/snapshot_vel.wgsl"),
    ),
    ("solve_color.wgsl", include_str!("narrow_solve/solve_color.wgsl")),
    (
        "solve_jacobi.wgsl",
        include_str!("narrow_solve/solve_jacobi.wgsl"),
    ),
    (
        "solve_jacobi_apply.wgsl",
        include_str!("narrow_solve/solve_jacobi_apply.wgsl"),
    ),
    ("pack_bodies.wgsl", include_str!("queries/pack_bodies.wgsl")),
    ("query_overlap.wgsl", include_str!("queries/query_overlap.wgsl")),
    ("query_rays.wgsl", include_str!("queries/query_rays.wgsl")),
    (
        "query_rays_static.wgsl",
        include_str!("queries/query_rays_static.wgsl"),
    ),
    (
        "query_shape_cast.wgsl",
        include_str!("queries/query_shape_cast.wgsl"),
    ),
    (
        "query_shape_cast_static.wgsl",
        include_str!("queries/query_shape_cast_static.wgsl"),
    ),
];

/// Byte offset of element `i` of an array of 32-bit words that starts at `base`.
const fn word(base: usize, i: usize) -> usize {
    base + i * size_of::<u32>()
}

fn storage_rows() -> Vec<ContractRow> {
    let node_min = std::mem::offset_of!(GpuStaticBvhNode, min);
    let node_max = std::mem::offset_of!(GpuStaticBvhNode, max);
    let proxy_min = std::mem::offset_of!(GpuStaticProxy, min);
    let proxy_max = std::mem::offset_of!(GpuStaticProxy, max);
    let points = std::mem::offset_of!(GpuContactManifold, points);
    let point = size_of::<[f32; 4]>();
    vec![
        contract_row!("", "AabbGpu", GpuAabb { lo => min, hi => max }),
        ContractRow::new(
            "",
            "StaticBvhNode",
            size_of::<GpuStaticBvhNode>(),
            vec![
                ("min_x", node_min),
                ("min_y", word(node_min, 1)),
                ("min_z", word(node_min, 2)),
                ("packed", std::mem::offset_of!(GpuStaticBvhNode, packed)),
                ("max_x", node_max),
                ("max_y", word(node_max, 1)),
                ("max_z", word(node_max, 2)),
                (
                    "proxy_offset",
                    std::mem::offset_of!(GpuStaticBvhNode, proxy_offset),
                ),
            ],
        ),
        ContractRow::new(
            "",
            "StaticProxy",
            size_of::<GpuStaticProxy>(),
            vec![
                ("min_x", proxy_min),
                ("min_y", word(proxy_min, 1)),
                ("min_z", word(proxy_min, 2)),
                ("body_id", std::mem::offset_of!(GpuStaticProxy, body_id)),
                ("max_x", proxy_max),
                ("max_y", word(proxy_max, 1)),
                ("max_z", word(proxy_max, 2)),
                ("primitive_id", std::mem::offset_of!(GpuStaticProxy, primitive_id)),
                (
                    "body_generation",
                    std::mem::offset_of!(GpuStaticProxy, body_generation),
                ),
                ("proxy_kind", std::mem::offset_of!(GpuStaticProxy, proxy_kind)),
                (
                    "material_index",
                    std::mem::offset_of!(GpuStaticProxy, material_index),
                ),
                ("edge_flags", std::mem::offset_of!(GpuStaticProxy, edge_flags)),
            ],
        ),
        ContractRow::new(
            "",
            "GpuContactManifold",
            size_of::<GpuContactManifold>(),
            vec![
                ("body_a", std::mem::offset_of!(GpuContactManifold, body_a)),
                ("body_b", std::mem::offset_of!(GpuContactManifold, body_b)),
                (
                    "point_count",
                    std::mem::offset_of!(GpuContactManifold, point_count),
                ),
                ("flags", std::mem::offset_of!(GpuContactManifold, flags)),
                (
                    "normal_compliance",
                    std::mem::offset_of!(GpuContactManifold, normal_compliance),
                ),
                ("p0", points),
                ("p1", points + point),
                ("p2", points + 2 * point),
                ("p3", points + 3 * point),
                ("lambdas", std::mem::offset_of!(GpuContactManifold, lambdas)),
                ("biases", std::mem::offset_of!(GpuContactManifold, biases)),
            ],
        ),
        contract_row!(
            "",
            "GpuDynamics",
            GpuDynamics {
                force_gravity_scale,
                torque_linear_damping,
                angular_damping_extra
            }
        ),
        contract_row!(
            "",
            "GpuSleep",
            GpuSleep {
                threshold,
                time,
                wake_flags,
                enable_sleep,
                max_extent
            }
        ),
        contract_row!(
            "",
            "GpuImpulseRecord",
            GpuImpulseRecord {
                impulse,
                point,
                cpu_body,
                generation,
                frame_lo,
                frame_hi
            }
        ),
        contract_row!(
            "",
            "GpuObstacleUpload",
            GpuObstacleUpload {
                pos_slot,
                orientation,
                linear_velocity,
                angular_velocity,
                aabb_min,
                aabb_max
            }
        ),
        contract_row!("", "GpuStaticPrim", GpuStaticPrim { p0, p1, p2 }),
        contract_row!("", "StaticPrim", GpuStaticPrim { p0, p1, p2 }),
        contract_row!(
            "",
            "GpuQueryBody",
            GpuQueryBody {
                pos_kind,
                orientation,
                shape,
                aabb_min_mask,
                aabb_max_type
            }
        ),
        contract_row!(
            "",
            "GpuRayQuery",
            GpuRayQuery {
                origin_max_dist,
                dir_mask
            }
        ),
        contract_row!(
            "",
            "GpuShapeCastQuery",
            GpuShapeCastQuery {
                pos_kind,
                orientation,
                shape,
                disp_mask
            }
        ),
        contract_row!("", "GpuOverlapQuery", GpuOverlapQuery { min_or_center_kind, max_or_radius_mask, slice_meta => meta }),
        contract_row!(
            "",
            "GpuRayHit",
            GpuRayHit {
                normal_fraction,
                hit_slot_source
            }
        ),
    ]
}

fn uniform_rows() -> Vec<ContractRow> {
    vec![
        contract_row!(
            "broadphase_tree.wgsl",
            "BroadphaseParams",
            BroadphaseUniform {
                n,
                max_pairs,
                count_index,
                n_internal,
                max_static_pairs,
                static_node_count,
                refit_par_rounds,
                refit_end_round,
                scene_min,
                scene_max
            }
        ),
        // Only the tree passes read the refit rounds; the other passes name the two words padding.
        contract_row!(
            "broadphase_morton.wgsl,broadphase_static.wgsl,broadphase_traverse.wgsl",
            "BroadphaseParams",
            BroadphaseUniform {
                n, max_pairs, count_index, n_internal, max_static_pairs, static_node_count,
                _pad0 => refit_par_rounds, _pad1 => refit_end_round, scene_min, scene_max
            }
        ),
        contract_row!(
            "",
            "SortUniform",
            SortUniform {
                n,
                num_tg,
                blocks_per_tg,
                extra_tg
            }
        ),
        contract_row!(
            "",
            "PassIndexUniform",
            PassValueUniform {
                value,
                _pad0,
                _pad1,
                _pad2
            }
        ),
        contract_row!("", "PassShiftUniform", PassValueUniform { shift => value, _pad0, _pad1, _pad2 }),
        contract_row!("", "RefitPassParams", PassValueUniform { round => value, _pad0, _pad1, _pad2 }),
        contract_row!(
            "",
            "ObstacleUploadParams",
            ObstacleUploadParams {
                upload_count,
                body_count,
                _pad0,
                _pad1
            }
        ),
        contract_row!(
            "",
            "IntegrateParams",
            IntegrateUniform {
                body_count,
                h,
                inv_dt,
                max_linear_speed,
                gravity
            }
        ),
        contract_row!(
            "",
            "SleepParams",
            SleepUniform {
                body_count,
                dt,
                time_to_sleep,
                world_enable_sleep
            }
        ),
        contract_row!(
            "",
            "NarrowSolveUniform",
            NarrowSolveUniform {
                body_count,
                max_manifolds,
                max_impulses,
                max_gs_colors,
                h,
                inv_h,
                compliance,
                friction,
                post_integrate,
                frame_dt,
                frame_lo,
                frame_hi,
                max_dyn_pairs,
                max_static_pairs,
                static_node_count,
                _pad0
            }
        ),
        contract_row!(
            "",
            "PackBodiesParams",
            PackBodiesParams {
                body_count,
                _pad0,
                _pad1,
                _pad2
            }
        ),
        contract_row!(
            "",
            "QueryParams",
            QueryParams {
                query_count,
                body_count,
                n_internal,
                static_node_count,
                out_header_words,
                out_total_words,
                _pad0,
                _pad1
            }
        ),
    ]
}

#[test]
fn every_bound_struct_matches_its_rust_type() {
    let mut rows = storage_rows();
    rows.extend(uniform_rows());
    let report = match ratchet_sources(false, SOURCES, &[], &rows, &[]) {
        Ok(report) => report,
        Err(err) => panic!("{err}"),
    };
    assert!(report.ok(), "{}", report.problems().join("\n"));
}

/// Every shader file under `src/` is in [`SOURCES`].
#[test]
fn every_shader_file_is_listed() {
    let mut dirs = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
    let mut found = Vec::new();
    while let Some(dir) = dirs.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => panic!("reading {}: {err}", dir.display()),
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "wgsl")
                && let Some(name) = path.file_name()
            {
                found.push(name.to_string_lossy().into_owned());
            }
        }
    }
    found.sort();
    let mut listed: Vec<&str> = SOURCES.iter().map(|(name, _)| *name).collect();
    listed.sort_unstable();
    assert_eq!(found, listed);
}
