// SPDX-License-Identifier: MPL-2.0
//! Checks every struct the GPU physics shaders bind against the Rust type that fills it
//! (`regia_render::shader_contract`).
//!
//! The rows are built here because the uniform types are private to modules behind the
//! `experimental_gpu_physics` feature, which `xtask` does not turn on.

const SHADERS: &[(&str, &str)] = &[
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
];

#[test]
fn every_bound_struct_matches_its_rust_type() {
    let mut rows = crate::gpu::contract_rows();
    rows.extend(crate::broadphase::gpu::contract_rows());
    rows.extend(crate::narrow_solve::gpu::contract_rows());
    let report = regia_render::ratchet_sources(false, SHADERS, &[], &rows, &[]).expect("shaders parse");
    assert!(report.ok(), "{}", report.problems().join("\n"));
    assert_eq!(report.covered, report.bound);
    assert!(report.bound >= SHADERS.len());
}
