// SPDX-License-Identifier: MPL-2.0
//! The static triangle set refuses hostile input before it allocates. A build, a merge or a
//! restore that breaks a cap answers with its typed error and no heap request sized by the
//! input, and a column query away from a cell boundary allocates nothing. Its own test binary:
//! it installs the counting allocator.

use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet, SurfaceLimits, SurfacesError};
use regia_phys_core::state::{self, DetWriter};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

/// Two floor triangles covering `[x0, x0 + 2] x [0, 2]` at `y = 0`.
fn slab(x0: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[x0, 0.0, 0.0], [x0 + 2.0, 0.0, 0.0], [x0 + 2.0, 0.0, 2.0]],
        [[x0, 0.0, 0.0], [x0 + 2.0, 0.0, 2.0], [x0, 0.0, 2.0]],
    ]
}

#[test]
fn refused_builds_merges_and_restores_allocate_nothing_past_the_cap() {
    let with = |f: fn(SurfaceLimits) -> SurfaceLimits| LayeredGroundParams {
        limits: f(SurfaceLimits::REGIA),
        ..LayeredGroundParams::default()
    };
    let params = with(|l| SurfaceLimits {
        max_triangles: 4,
        max_holes: 2,
        max_hole_vertices: 8,
        ..l
    });
    let base = slab(0.0);
    let set = StaticTriSet::new_with(&base, &[], params).expect("base set");
    let many: Vec<_> = (0..32).flat_map(|i| slab(i as f32)).collect();
    let hole = vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]];
    let holes: Vec<Vec<[f32; 2]>> = (0..64).map(|_| hole.clone()).collect();
    let nine = vec![[9.0, 9.0]; 9];
    assert!(many.len() > params.limits.max_triangles);
    assert!(holes.len() > params.limits.max_holes);
    assert!(nine.len() > params.limits.max_hole_vertices);

    // A merge over any cap returns the typed error before one merge buffer exists.
    let (result, counted) = alloc_counter::measure(|| set.merged_with_holes(&many, &[], &[]));
    assert_eq!(result.err(), Some(SurfacesError::TooManyTriangles(2 + 64)));
    assert_eq!(
        (counted.allocs, counted.bytes),
        (0, 0),
        "a refused merge allocated"
    );
    let (result, counted) = alloc_counter::measure(|| set.merged_with_holes(&base[..1], &[], &holes));
    assert_eq!(result.err(), Some(SurfacesError::TooManyHoles(64)));
    assert_eq!(
        (counted.allocs, counted.bytes),
        (0, 0),
        "a refused merge allocated"
    );
    let (result, counted) =
        alloc_counter::measure(|| set.merged_with_holes(&base[..1], &[], std::slice::from_ref(&nine)));
    assert_eq!(result.err(), Some(SurfacesError::TooManyHoleVertices(9)));
    assert_eq!(
        (counted.allocs, counted.bytes),
        (0, 0),
        "a refused merge allocated"
    );
    // The same triangles under caps that fit them merge, so the refusals above are the caps.
    set.merged_with_holes(&base[..1], &[], &holes[..2]).expect("fits");

    // A build checks the triangle count and the holes before allocating.
    let (result, counted) = alloc_counter::measure(|| StaticTriSet::new_with(&many, &[], params));
    assert_eq!(result.err(), Some(SurfacesError::TooManyTriangles(64)));
    assert_eq!(
        (counted.allocs, counted.bytes),
        (0, 0),
        "a refused build allocated"
    );
    let (result, counted) = alloc_counter::measure(|| StaticTriSet::new_with(&[], &holes, params));
    assert_eq!(result.err(), Some(SurfacesError::TooManyHoles(64)));
    assert_eq!(
        (counted.allocs, counted.bytes),
        (0, 0),
        "a refused build allocated"
    );
    let roomy = with(|l| SurfaceLimits {
        max_holes: 64,
        max_hole_vertices: 100,
        ..l
    });
    let (result, counted) = alloc_counter::measure(|| StaticTriSet::new_with(&[], &holes, roomy));
    assert_eq!(result.err(), Some(SurfacesError::TooManyHoleVertices(192)));
    assert_eq!(
        (counted.allocs, counted.bytes),
        (0, 0),
        "a refused build allocated"
    );

    // A restore refuses the hole counts the stream announces beyond its own caps before it
    // reads them: bounded polygon metadata and error text, never the announced vertex buffer.
    let frame = |holes: &[usize]| {
        let p = params;
        let mut w = DetWriter::new();
        for v in [
            p.walkable_ny,
            p.step_up,
            p.head_clearance,
            p.wall_foot,
            p.wall_radius_min,
            p.wall_radius_max,
            p.cell,
            p.overhead_reach,
            p.lost_depth,
            p.ride_base,
            p.ride_kink,
            p.ride_fall,
            p.shot_step,
        ] {
            w.f32(v);
        }
        w.u32(p.shot_max_steps);
        w.u32(p.shot_refine);
        for v in [
            p.edge_slack,
            p.overhead_clearance_eps,
            p.head_slop,
            p.roof_normal_epsilon,
        ] {
            w.f32(v);
        }
        w.u32(p.wall_passes);
        w.u64(p.limits.max_triangles as u64);
        w.u64(p.limits.max_cells as u64);
        w.u64(p.limits.max_references as u64);
        w.u64(p.limits.max_axis_cells as u64);
        w.u64(p.limits.max_holes as u64);
        w.u64(p.limits.max_hole_vertices as u64);
        w.u64(0);
        w.length(0);
        w.length(holes.len());
        for &n in holes {
            w.length(n);
        }
        state::frame(
            state::SnapshotKind::State,
            <StaticTriSet as regia_phys_core::Snapshot>::STATE_TAG,
            2,
            1,
            w,
        )
        .expect("frame")
    };
    let excessive_holes = frame(&[3; 64]);
    let excessive_vertices = frame(&[1 << 20]);
    for bytes in [&excessive_holes, &excessive_vertices] {
        let (result, counted) = alloc_counter::measure(|| state::restore::<StaticTriSet>(bytes));
        assert!(
            counted.bytes <= 256,
            "a refused restore asked for {} bytes",
            counted.bytes
        );
        assert_eq!(result.as_ref().err().map(|e| e.code()), Some("bad_value"));
    }

    // A column query whose slack square lies in one cell works on the grid's own list.
    let mut floors = Vec::with_capacity(4);
    let (_, counted) = alloc_counter::measure(|| {
        let _ = set.highest_floor(1.0, 1.0, 5.0);
        set.floors_at(1.0, 1.0, &mut floors);
    });
    assert_eq!(
        (counted.allocs, counted.bytes),
        (0, 0),
        "a single-cell column query allocated"
    );
    assert_eq!(floors.len(), 2);

    let thin = StaticTriSet::new(
        &[[
            [0.0, 1.0, 0.0],
            [2.0, 1.0, f32::from_bits(2.0_f32.to_bits() + 1)],
            [1.0, 1.0, 1.0],
        ]],
        &[],
    )
    .expect("thin triangle");
    let (height, counted) = alloc_counter::measure(|| {
        thin.floors_at(8.0, 8.0, &mut floors);
        thin.highest_floor(8.0, 8.0, 2.0)
    });
    assert!(floors.is_empty());
    assert_eq!(height, None);
    assert_eq!(
        (counted.allocs, counted.bytes),
        (0, 0),
        "filtering a borrowed cell allocated"
    );
}
