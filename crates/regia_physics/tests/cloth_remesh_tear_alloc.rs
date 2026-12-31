// SPDX-License-Identifier: MPL-2.0
//! Zero-allocation steady-state check for re-meshed cloth tearing (spec 55 test 18, ADR-17299).
//!
//! Runs in its own test binary because it installs a counting global allocator.

use regia_core::math::Vec3;
use regia_physics::cloth::{ClothConfig, ClothGrid, ClothSolver, RemeshTearParams};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

fn allocations() -> usize {
    alloc_counter::thread_allocs() as usize
}

#[test]
fn remesh_tear_steady_state_allocates_nothing_before_and_after_tearing() {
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
    s.set_remesh_tear(Some(RemeshTearParams {
        enabled: true,
        toughness: 1.35,
        max_splits_per_step: 4,
        max_added_particles: 256,
        min_edge_length: 0.005,
        snap_fraction: 0.12,
        fallback_per_edge: true,
        max_fallback_per_step: 4,
    }))
    .expect("remesh");

    let mut out = Vec::new();
    // Phase 1: warm up below fracture threshold and confirm zero allocations in steady state.
    for _ in 0..10 {
        s.step(1.0 / 60.0).expect("step");
        s.output(&mut out);
    }
    let before_untorn = allocations();
    for _ in 0..50 {
        s.step(1.0 / 60.0).expect("step");
        s.output(&mut out);
    }
    let untorn_allocs = allocations() - before_untorn;
    assert_eq!(
        untorn_allocs, 0,
        "steady-state step with remesh tearing armed allocated before tearing"
    );

    // Phase 2: pull past toughness so remesh splits occur, then unpin the bottom edge so stress
    // relaxes below threshold and confirm zero allocations in post-tear steady state.
    for _ in 0..60 {
        for &p in &bottom {
            let cur = s.particles()[p].position;
            s.set_position(p, cur + Vec3::new(0.004, 0.015, 0.0))
                .expect("pull");
        }
        s.step(1.0 / 60.0).expect("step");
        if s.remesh_tear_stats().remesh_splits >= 2 {
            break;
        }
    }
    assert!(s.remesh_tear_stats().remesh_splits >= 2, "expected remesh splits");
    assert!(s.remesh_tear_stats().added_particles > 0);

    for &p in &bottom {
        s.unpin(p, 25.0).expect("unpin");
    }
    let mut events = Vec::new();
    s.drain_remesh_tears(&mut events);
    // Warm up after topology change so scratch buffers and guard copies settle.
    for _ in 0..20 {
        s.step(1.0 / 60.0).expect("step");
        s.output(&mut out);
    }
    let warm = s.remesh_tear_stats();
    let before_post_tear = allocations();
    for _ in 0..50 {
        s.step(1.0 / 60.0).expect("step");
        s.output(&mut out);
    }
    let released_allocs = allocations() - before_post_tear;
    let end = s.remesh_tear_stats();

    // Capture both counters before draining or printing, even if a late split fails the test.
    eprintln!(
        "remesh allocations untorn={untorn_allocs} released={released_allocs} splits={}..{} fallback={}..{}",
        warm.remesh_splits, end.remesh_splits, warm.fallback_cuts, end.fallback_cuts
    );
    s.drain_remesh_tears(&mut events);
    assert_eq!(
        events.len(),
        end.remesh_splits,
        "missing or duplicate split events"
    );
    assert_eq!(
        end.remesh_splits,
        warm.remesh_splits,
        "expected stress to stay below threshold after release, unexpected splits: {:?}",
        &events[warm.remesh_splits..]
    );
    assert_eq!(
        end.fallback_cuts, warm.fallback_cuts,
        "unexpected per-edge cuts after release"
    );
    assert_eq!(
        released_allocs, 0,
        "steady-state step after remeshed tearing allocated"
    );
}
