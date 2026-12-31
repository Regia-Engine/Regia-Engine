// SPDX-License-Identifier: MPL-2.0
//! Unit and determinism tests for [`crate::flight`] (ADR-17305).

use super::*;

/// Appends an axis-aligned solid box as 12 triangles in integer millimeters.
fn push_box(tris: &mut Vec<[[i32; 3]; 3]>, lo: [i32; 3], hi: [i32; 3]) {
    let [x0, y0, z0] = lo;
    let [x1, y1, z1] = hi;
    let v = [
        [x0, y0, z0],
        [x1, y0, z0],
        [x1, y1, z0],
        [x0, y1, z0],
        [x0, y0, z1],
        [x1, y0, z1],
        [x1, y1, z1],
        [x0, y1, z1],
    ];
    let faces = [
        [0, 1, 2, 3], // -Z
        [5, 4, 7, 6], // +Z
        [4, 0, 3, 7], // -X
        [1, 5, 6, 2], // +X
        [4, 5, 1, 0], // -Y
        [3, 2, 6, 7], // +Y
    ];
    for f in faces {
        tris.push([v[f[0]], v[f[1]], v[f[2]]]);
        tris.push([v[f[0]], v[f[2]], v[f[3]]]);
    }
}

/// Verifies that every sub-sample along a path's segments lies in a free voxel and satisfies
/// constraints.
fn assert_path_clear(octree: &FlightOctree, path: &FlightPath, constraints: &FlightConstraints) {
    assert!(!path.waypoints_mm.is_empty(), "path must have waypoints");
    for pair in path.waypoints_mm.windows(2) {
        let a = pair[0];
        let b = pair[1];
        assert!(
            octree.has_line_of_sight(a, b, constraints),
            "segment {a:?} -> {b:?} failed exact supercover 3D DDA clearance"
        );
        // Also dense-sample every ~200 mm along the segment.
        let dist = query::dist3_mm(a, b);
        let steps = (dist / 200).clamp(1, 256);
        for s in 0..=steps {
            let p = [
                (i64::from(a[0]) + (i64::from(b[0] - a[0]) * s as i64) / steps as i64) as i32,
                (i64::from(a[1]) + (i64::from(b[1] - a[1]) * s as i64) / steps as i64) as i32,
                (i64::from(a[2]) + (i64::from(b[2] - a[2]) * s as i64) / steps as i64) as i32,
            ];
            assert!(
                octree.is_point_free(p),
                "sample {p:?} along {a:?}->{b:?} clipped occupied voxel"
            );
            if let Some(lo) = constraints.min_altitude_mm {
                assert!(p[1] >= lo, "sample {p:?} below min_altitude {lo}");
            }
            if let Some(hi) = constraints.max_altitude_mm {
                assert!(p[1] <= hi, "sample {p:?} above max_altitude {hi}");
            }
        }
    }
}

#[test]
fn empty_sky_tile_collapses_to_single_root_node() {
    let params = FlightBuildParams {
        voxel_size_mm: 1_000,
        tile_voxels: 32,
        agent_radius_mm: 500,
        bounds_min_mm: Some([0, 0, 0]),
        bounds_max_mm: Some([31_000, 31_000, 31_000]),
        ..Default::default()
    };
    let octree = FlightOctree::build(params, &[]).expect("explicit bounds allow empty sky");
    assert_eq!(octree.tile_count(), 1);
    assert_eq!(octree.node_count(), 1, "empty sky tile must be 1 root node");
    assert_eq!(octree.leaf_brick_count(), 0);
    assert_eq!(octree.occupied_voxel_count(), 0);
    assert!(octree.is_point_free([15_000, 15_000, 15_000]));
}

#[test]
fn radius_inflation_blocks_narrow_slit_for_large_agent_but_passes_small_agent() {
    // Two walls at X=16 m leaving a 3.0 m gap in Z (Z = 14.5..17.5 m).
    let mut tris = Vec::new();
    push_box(&mut tris, [15_000, 0, 0], [17_000, 32_000, 14_500]);
    push_box(&mut tris, [15_000, 0, 17_500], [17_000, 32_000, 32_000]);

    let base = FlightBuildParams {
        voxel_size_mm: 1_000,
        tile_voxels: 32,
        bounds_min_mm: Some([0, 0, 0]),
        bounds_max_mm: Some([31_000, 31_000, 31_000]),
        ..Default::default()
    };
    let small = FlightOctree::build(
        FlightBuildParams {
            agent_radius_mm: 200,
            ..base
        },
        &tris,
    )
    .expect("small builds");
    let large = FlightOctree::build(
        FlightBuildParams {
            agent_radius_mm: 1_800,
            ..base
        },
        &tris,
    )
    .expect("large builds");

    assert!(
        small.is_point_free([16_000, 16_000, 16_000]),
        "small flyer fits through 3 m gap"
    );
    assert!(
        !large.is_point_free([16_000, 16_000, 16_000]),
        "large flyer (r=1.8 m) cannot pass 3 m gap"
    );

    let mut scratch = FlightScratch::default();
    let constraints = FlightConstraints::default();
    let small_path = small
        .find_path(
            [4_000, 16_000, 16_000],
            [28_000, 16_000, 16_000],
            &constraints,
            &mut scratch,
        )
        .expect("small flyer passes through slit");
    assert_path_clear(&small, &small_path, &constraints);

    let large_err = large
        .find_path(
            [4_000, 16_000, 16_000],
            [28_000, 16_000, 16_000],
            &constraints,
            &mut scratch,
        )
        .expect_err("large flyer cannot pass closed slit within bounded tile");
    assert_eq!(large_err, FlightQueryError::NoPath);
}

#[test]
fn neighbor_links_bridge_levels_and_tile_borders() {
    // Geometry only in tile (0, 0, 0); tile (1, 0, 0) is empty open sky (single 32^3 Free root).
    let mut tris = Vec::new();
    push_box(&mut tris, [28_000, 0, 0], [30_000, 12_000, 32_000]);

    let params = FlightBuildParams {
        voxel_size_mm: 1_000,
        tile_voxels: 32,
        agent_radius_mm: 500,
        bounds_min_mm: Some([0, 0, 0]),
        bounds_max_mm: Some([63_000, 31_000, 31_000]),
        ..Default::default()
    };
    let octree = FlightOctree::build(params, &tris).expect("builds");
    assert_eq!(octree.tile_count(), 2);
    assert_eq!(
        octree.tile(TileCoord::new(1, 0, 0)).expect("tile 1").nodes.len(),
        1,
        "east tile is single coarse open-sky node"
    );
    assert!(
        octree.tile(TileCoord::new(0, 0, 0)).expect("tile 0").nodes.len() > 1,
        "west tile is subdivided near wall"
    );

    let mut scratch = FlightScratch::default();
    let constraints = FlightConstraints::default();
    let path = octree
        .find_path(
            [4_000, 4_000, 16_000],
            [56_000, 16_000, 16_000],
            &constraints,
            &mut scratch,
        )
        .expect("route crosses from subdivided tile into coarse sky tile");
    assert_path_clear(&octree, &path, &constraints);
    assert!(
        path.waypoints_mm.iter().any(|w| w[1] >= 12_500),
        "path climbs over 12 m wall: {:?}",
        path.waypoints_mm
    );
}

#[test]
fn incremental_rebuild_matches_full_build_digest_bit_for_bit() {
    let mut base_tris = Vec::new();
    push_box(&mut base_tris, [0, 0, 0], [64_000, 2_000, 64_000]);

    let params = FlightBuildParams {
        voxel_size_mm: 1_000,
        tile_voxels: 32,
        agent_radius_mm: 500,
        bounds_min_mm: Some([0, 0, 0]),
        bounds_max_mm: Some([63_000, 31_000, 63_000]),
        ..Default::default()
    };
    let mut inc = FlightOctree::build(params, &base_tris).expect("base build");
    let orig_digest = inc.content_digest();

    // Insert a pillar spanning a tile boundary at X=32 m.
    let mut with_pillar = base_tris.clone();
    push_box(
        &mut with_pillar,
        [30_000, 2_000, 20_000],
        [34_000, 22_000, 24_000],
    );

    let full = FlightOctree::build(params, &with_pillar).expect("full build");
    let rebuild = inc
        .rebuild_region(
            [30_000, 2_000, 20_000],
            [34_000, 22_000, 24_000],
            &with_pillar,
            false,
        )
        .expect("incremental rebuild");
    assert_eq!(rebuild.rebuilt.len(), 2, "pillar touches two adjacent X tiles");
    assert_eq!(
        inc.content_digest(),
        full.content_digest(),
        "incremental rebuild must equal fresh full build bit for bit"
    );

    // Removing the pillar restores the exact original digest.
    inc.rebuild_region(
        [30_000, 2_000, 20_000],
        [34_000, 22_000, 24_000],
        &base_tris,
        false,
    )
    .expect("restore");
    assert_eq!(inc.content_digest(), orig_digest);
}

#[test]
fn memory_budget_limit_rejects_oversized_build() {
    let mut tris = Vec::new();
    for i in 0..8 {
        let x = i * 4_000;
        push_box(&mut tris, [x, 0, 0], [x + 1_000, 24_000, 24_000]);
    }
    let params = FlightBuildParams {
        voxel_size_mm: 1_000,
        tile_voxels: 32,
        agent_radius_mm: 500,
        max_memory_bytes: 4096,
        bounds_min_mm: Some([0, 0, 0]),
        bounds_max_mm: Some([31_000, 31_000, 31_000]),
        ..Default::default()
    };
    let err = FlightOctree::build(params, &tris).expect_err("must enforce memory ceiling");
    assert!(matches!(err, FlightBuildError::MemoryBudgetExceeded { .. }));
    assert_eq!(err.code(), "nav_flight_memory_budget");
}

/// A long slab must be refused at the first tile over the limit, not after every tile is built.
#[test]
fn oversized_build_stops_at_the_first_tile_over_the_limit() {
    let params = FlightBuildParams {
        max_memory_bytes: 1024 * 1024,
        ..FlightBuildParams::default()
    };
    let mut slab = Vec::new();
    push_box(&mut slab, [0, 0, 0], [6_400_000, 1000, 32_000]);
    let err = FlightOctree::build(params, &slab).expect_err("6.4 km of floor does not fit 1 MiB");
    let FlightBuildError::MemoryBudgetExceeded { needed, limit } = err else {
        panic!("wrong error: {err}");
    };
    // One 32-voxel tile holds at most 585 nodes, well under 128 KiB.
    assert!(
        needed > limit && needed < limit + 128 * 1024,
        "{needed} of {limit}"
    );
}

/// A tile range that cannot fit even as empty sky is refused before any per-tile allocation.
#[test]
fn oversized_empty_tile_range_is_refused_before_binning() {
    let params = FlightBuildParams {
        bounds_min_mm: Some([0, 0, 0]),
        bounds_max_mm: Some([32_000_000, 31_999, 32_000_000 - 1]),
        ..FlightBuildParams::default()
    };
    let err = FlightOctree::tile_inputs(params, &[]).expect_err("a million tiles do not fit 64 MiB");
    assert_eq!(err.code(), "nav_flight_memory_budget");
}

#[test]
fn solid_interiors_cross_tile_boundaries_but_open_surfaces_stay_hollow() {
    let params = FlightBuildParams {
        bounds_min_mm: Some([-32_000; 3]),
        bounds_max_mm: Some([63_999; 3]),
        ..Default::default()
    };
    let mut tris = Vec::new();
    push_box(&mut tris, [-4_000; 3], [40_000; 3]);
    let mut solid = FlightOctree::build(params, &tris).expect("multi-tile box");
    let middle = [16_000; 3];
    assert!(!solid.is_point_free(middle), "the whole central tile is enclosed");
    assert!(
        !solid.is_point_free([36_500; 3]),
        "voxel lies under a face diagonal"
    );
    assert!(solid.is_point_free([42_000; 3]));
    let digest = solid.content_digest();
    tris.reverse();
    for triangle in &mut tris {
        triangle.swap(0, 2);
    }
    let tile = TileCoord::new(0, 0, 0);
    solid.rebuild_tile(tile, &tris).expect("rebuild");
    assert_eq!(solid.content_digest(), digest);
    let reversed = FlightOctree::build(params, &tris).expect("reversed");
    assert_eq!(reversed.content_digest(), digest);

    tris.truncate(10);
    let open = FlightOctree::build(params, &tris).expect("open shell");
    assert!(open.is_point_free(middle));
    assert!(!open.is_point_free([40_000, 16_000, 16_000]));
}

#[test]
fn snap_reaches_a_free_voxel_face_even_when_its_center_is_out_of_range() {
    let bounds = FlightBuildParams {
        bounds_min_mm: Some([0; 3]),
        bounds_max_mm: Some([31_999; 3]),
        ..Default::default()
    };
    let sky = FlightOctree::build(bounds, &[]).expect("sky");
    let start = [-350, 14_500, 14_500];
    let goal = [5_000, 14_500, 14_500];
    let mut constraints = FlightConstraints {
        snap_radius_mm: 350,
        ..Default::default()
    };
    let mut scratch = FlightScratch::default();
    let path = sky
        .find_path(start, goal, &constraints, &mut scratch)
        .expect("reach tile");
    assert!(path.snapped_start);
    assert_eq!(path.waypoints_mm[0], [0, 14_500, 14_500]);
    assert_path_clear(&sky, &path, &constraints);
    constraints.snap_radius_mm -= 1;
    assert_eq!(
        sky.find_path(start, goal, &constraints, &mut scratch),
        Err(FlightQueryError::StartBlocked)
    );
}

#[test]
fn start_and_goal_snap_out_of_solid_obstacles() {
    let mut tris = Vec::new();
    // 2 m thick obstacle blocks: at 1 m voxel size + 0.5 m radius inflation their interiors are
    // fully occupied so endpoints placed inside them must snap out to the nearest free voxel.
    push_box(&mut tris, [2_000, 2_000, 2_000], [4_000, 4_000, 4_000]);
    push_box(&mut tris, [26_000, 2_000, 26_000], [28_000, 4_000, 28_000]);

    let params = FlightBuildParams {
        voxel_size_mm: 1_000,
        tile_voxels: 32,
        agent_radius_mm: 500,
        bounds_min_mm: Some([0, 0, 0]),
        bounds_max_mm: Some([31_000, 31_000, 31_000]),
        ..Default::default()
    };
    let octree = FlightOctree::build(params, &tris).expect("builds");
    assert!(!octree.is_point_free([3_000, 3_000, 3_000]));
    assert!(!octree.is_point_free([27_000, 3_000, 27_000]));

    let mut scratch = FlightScratch::default();
    let constraints = FlightConstraints {
        snap_radius_mm: 8_000,
        ..Default::default()
    };
    let path = octree
        .find_path(
            [3_000, 3_000, 3_000],
            [27_000, 3_000, 27_000],
            &constraints,
            &mut scratch,
        )
        .expect("snaps both endpoints out of boxes");
    assert!(path.snapped_start);
    assert!(path.snapped_goal);
    assert_path_clear(&octree, &path, &constraints);

    let no_snap = FlightConstraints {
        snap_radius_mm: 0,
        ..Default::default()
    };
    assert_eq!(
        octree.find_path(
            [3_000, 3_000, 3_000],
            [16_000, 16_000, 16_000],
            &no_snap,
            &mut scratch
        ),
        Err(FlightQueryError::StartBlocked)
    );
}

#[test]
fn altitude_band_ceiling_and_no_fly_volumes_are_respected() {
    let params = FlightBuildParams {
        voxel_size_mm: 1_000,
        tile_voxels: 32,
        agent_radius_mm: 500,
        bounds_min_mm: Some([0, 0, 0]),
        bounds_max_mm: Some([63_000, 31_000, 31_000]),
        ..Default::default()
    };
    // Wall up to Y=18 m across middle Z=0..20 m (open around Z=22..31 m and above Y=19 m).
    let mut tris = Vec::new();
    push_box(&mut tris, [28_000, 0, 0], [34_000, 18_000, 20_000]);
    let octree = FlightOctree::build(params, &tris).expect("builds");

    let mut scratch = FlightScratch::default();
    // Ceiling at 14 m + floor at 4 m + cylindrical no-fly zone blocking the straight bypass.
    let constraints = FlightConstraints {
        min_altitude_mm: Some(4_000),
        max_altitude_mm: Some(14_000),
        no_fly: vec![
            NoFlyVolume::Cylinder {
                base_mm: [45_000, 0, 16_000],
                radius_mm: 4_000,
                height_mm: 30_000,
            },
            NoFlyVolume::Sphere {
                center_mm: [18_000, 10_000, 16_000],
                radius_mm: 3_000,
            },
        ],
        ..Default::default()
    };
    let path = octree
        .find_path(
            [6_000, 10_000, 10_000],
            [58_000, 10_000, 10_000],
            &constraints,
            &mut scratch,
        )
        .expect("finds constrained route around wall, sphere, and cylinder under ceiling");
    assert_path_clear(&octree, &path, &constraints);
    for w in &path.waypoints_mm {
        assert!(
            w[1] >= 4_000 && w[1] <= 14_000,
            "waypoint {w:?} violated altitude band [4000, 14000]"
        );
    }
}

#[test]
fn open_sky_cost_prefers_climbing_over_hugging_narrow_corridor() {
    // A 48 m long narrow trough at Y=0..6 m (width 4 m between tall walls at Z=12..14 and
    // Z=18..20) with wide open sky above Y=8 m.
    let mut tris = Vec::new();
    push_box(&mut tris, [4_000, 0, 11_000], [60_000, 6_000, 14_000]);
    push_box(&mut tris, [4_000, 0, 18_000], [60_000, 6_000, 21_000]);
    push_box(&mut tris, [0, 0, 0], [64_000, 1_000, 32_000]);

    let params = FlightBuildParams {
        voxel_size_mm: 1_000,
        tile_voxels: 32,
        agent_radius_mm: 500,
        bounds_min_mm: Some([0, 0, 0]),
        bounds_max_mm: Some([63_000, 63_000, 31_000]),
        ..Default::default()
    };
    let octree = FlightOctree::build(params, &tris).expect("builds");
    let mut scratch = FlightScratch::default();

    let sky_bias = FlightConstraints {
        cost: FlightCostParams {
            size_cost_permille: [2500, 2200, 1900, 1500, 1200, 1000, 1000],
        },
        ..Default::default()
    };
    let uniform = FlightConstraints {
        cost: FlightCostParams::uniform(),
        ..Default::default()
    };

    let sky_path = octree
        .find_path(
            [6_000, 3_500, 16_000],
            [58_000, 3_500, 16_000],
            &sky_bias,
            &mut scratch,
        )
        .expect("sky path");
    let low_path = octree
        .find_path(
            [6_000, 3_500, 16_000],
            [58_000, 3_500, 16_000],
            &uniform,
            &mut scratch,
        )
        .expect("uniform path");

    assert_path_clear(&octree, &sky_path, &sky_bias);
    assert_path_clear(&octree, &low_path, &uniform);

    let max_y_sky = sky_path.waypoints_mm.iter().map(|w| w[1]).max().unwrap_or(0);
    let max_y_low = low_path.waypoints_mm.iter().map(|w| w[1]).max().unwrap_or(0);
    assert!(
        max_y_sky > max_y_low + 4_000,
        "sky-weighted route should climb into cheaper coarse sky nodes: sky_max_y={max_y_sky}, low_max_y={max_y_low}"
    );
}

fn baffled_cavern() -> (FlightBuildParams, Vec<[[i32; 3]; 3]>) {
    // Vaulted cavern with staggered baffles forcing multi-turn 3D navigation.
    let mut tris = Vec::new();
    push_box(&mut tris, [0, 0, 0], [64_000, 2_000, 32_000]); // floor
    push_box(&mut tris, [0, 22_000, 0], [64_000, 24_000, 32_000]); // cavern ceiling
    push_box(&mut tris, [16_000, 2_000, 0], [19_000, 22_000, 20_000]); // baffle 1
    push_box(&mut tris, [32_000, 2_000, 12_000], [35_000, 22_000, 32_000]); // baffle 2
    push_box(&mut tris, [48_000, 10_000, 0], [51_000, 22_000, 32_000]); // hanging stalactite wall

    let params = FlightBuildParams {
        voxel_size_mm: 1_000,
        tile_voxels: 32,
        agent_radius_mm: 500,
        bounds_min_mm: Some([0, 0, 0]),
        bounds_max_mm: Some([63_000, 31_000, 31_000]),
        ..Default::default()
    };
    (params, tris)
}

#[test]
fn negative_tile_corner_path_is_pinned_on_every_arch() {
    // Three 32 m tiles form an L. The diagonal touches an unloaded tile at the origin.
    let params = FlightBuildParams {
        bounds_min_mm: Some([-32_000, 0, -32_000]),
        bounds_max_mm: Some([31_999; 3]),
        ..Default::default()
    };
    let mut octree = FlightOctree::build(params, &[]).expect("sky");
    assert!(octree.remove_tile(TileCoord::new(0, 0, -1)));
    let start = [-16_000, 16_000, -16_000];
    let goal = [16_000; 3];
    let constraints = FlightConstraints::default();
    assert!(!octree.has_line_of_sight(start, goal, &constraints));
    // Two smoothing passes halve the corner offset twice. Each leg then measures
    // floor(sqrt(12_000² + 20_000²)) = 23_323 mm in a 1000 permille root node.
    let expected = FlightPath {
        waypoints_mm: vec![start, [-4_000, 16_000, 4_000], goal],
        length_mm: 46_646,
        cost: 46_646_000,
        expansions: 3,
        snapped_start: false,
        snapped_goal: false,
    };
    let path = octree
        .find_path(start, goal, &constraints, &mut FlightScratch::default())
        .expect("route around unloaded corner");
    assert_eq!(path, expected);
    assert_path_clear(&octree, &path, &constraints);
}

#[test]
fn cavern_search_visits_neighbor_faces_at_most_once_per_expansion() {
    let (params, tris) = baffled_cavern();
    let octree = FlightOctree::build(params, &tris).expect("cavern builds");
    let mut scratch = FlightScratch::default();
    let path = octree
        .find_path(
            [5_000, 12_000, 6_000],
            [59_000, 6_000, 24_000],
            &FlightConstraints::default(),
            &mut scratch,
        )
        .expect("cavern route");
    assert!(scratch.neighbor_scans > 0);
    assert!(
        scratch.neighbor_scans <= path.expansions,
        "{} neighbor scans for {} expansions",
        scratch.neighbor_scans,
        path.expansions
    );
}

#[test]
fn cavern_path_is_pinned_on_every_arch() {
    let (params, mut tris) = baffled_cavern();
    let octree = FlightOctree::build(params, &tris).expect("cavern builds");
    let start = [5_000, 12_000, 6_000];
    let goal = [59_000, 6_000, 24_000];
    let constraints = FlightConstraints::default();
    let path = octree
        .find_path(start, goal, &constraints, &mut FlightScratch::default())
        .expect("cavern route");
    assert_path_clear(&octree, &path, &constraints);
    assert!(path.waypoints_mm.len() > 2);

    // Reverse both the triangle order and dense slot assignment. Neither is a geometric tie-break.
    tris.reverse();
    let mut streamed = FlightOctree::empty(params).expect("empty octree");
    for x in [1, 0] {
        streamed
            .rebuild_tile(TileCoord::new(x, 0, 0), &tris)
            .expect("load tile");
    }
    assert_eq!(streamed.content_digest(), octree.content_digest());
    let mut job = streamed
        .start_path_job(start, goal, constraints)
        .expect("start job");
    loop {
        match job.step(&streamed, 7) {
            FlightJobStatus::InProgress { .. } => continue,
            FlightJobStatus::Complete(sliced) => {
                assert_eq!(sliced, path);
                break;
            }
            FlightJobStatus::Failed(e) => panic!("streamed route failed: {e}"),
        }
    }
    let digests = (octree.content_digest(), path.digest());
    println!("flight pin octree={:016x} path={:016x}", digests.0, digests.1);
    assert_eq!(FLIGHT_NAV_BITS_VERSION, 2);
    assert_eq!(digests, (0xf02d_2109_19b3_21b0, 0x6d22_3a48_8198_07ca));
}

#[test]
fn job_rejects_a_rebuilt_octree_before_reusing_node_indices() {
    let (params, tris) = baffled_cavern();
    let mut octree = FlightOctree::build(params, &tris).expect("cavern builds");
    let mut job = octree
        .start_path_job(
            [5_000, 12_000, 6_000],
            [59_000, 6_000, 24_000],
            FlightConstraints::default(),
        )
        .expect("start job");
    assert!(matches!(job.step(&octree, 1), FlightJobStatus::InProgress { .. }));
    let before = job.expansions();
    octree
        .rebuild_tile(TileCoord::new(0, 0, 0), &[])
        .expect("clear first tile");
    assert_ne!(job.octree_revision(), octree.revision());
    assert!(matches!(
        job.step(&octree, 1),
        FlightJobStatus::Failed(FlightQueryError::InvalidInput(_))
    ));
    assert_eq!(job.expansions(), before);
}

#[test]
fn job_accepts_a_snapshot_clone_but_rejects_a_different_build_at_the_same_revision() {
    let (params, tris) = baffled_cavern();
    let original = FlightOctree::build(params, &tris).expect("cavern builds");
    let other = FlightOctree::build(params, &[]).expect("clear sky");
    assert_eq!(original.revision(), other.revision());
    let mut job = original
        .start_path_job(
            [5_000, 12_000, 6_000],
            [59_000, 6_000, 24_000],
            FlightConstraints::default(),
        )
        .expect("start job");
    let copy = original.clone();
    assert!(original.shares_snapshot(&copy));
    assert!(!original.shares_snapshot(&other));
    assert!(matches!(job.step(&copy, 1), FlightJobStatus::InProgress { .. }));
    assert!(matches!(
        job.step(&other, 1),
        FlightJobStatus::Failed(FlightQueryError::InvalidInput(_))
    ));
}

#[test]
fn sight_line_checks_the_last_voxel_at_an_exact_boundary() {
    let params = FlightBuildParams {
        bounds_min_mm: Some([0; 3]),
        bounds_max_mm: Some([31_999; 3]),
        ..Default::default()
    };
    let mut octree = FlightOctree::build(params, &[]).expect("empty sky");
    let constraints = FlightConstraints::default();
    let start = [30_500, 12_500, 9_500];
    let edge = [32_000, 12_500, 9_500];
    assert!(octree.has_line_of_sight(start, [31_999, 12_500, 9_500], &constraints));
    assert!(!octree.has_line_of_sight(start, edge, &constraints));
    assert!(!octree.has_line_of_sight(edge, start, &constraints));

    // At an exact corner the start and end are loaded, but both side tiles are missing.
    octree
        .rebuild_tile(TileCoord::new(1, 0, 1), &[])
        .expect("load diagonal");
    let corner = [32_000, 12_500, 32_000];
    assert!(octree.is_point_free(corner));
    assert!(!octree.has_line_of_sight(start, corner, &constraints));
    assert!(!octree.has_line_of_sight(corner, start, &constraints));

    let mut wall = Vec::new();
    push_box(&mut wall, [32_700, 0, 0], [33_000, 22_000, 16_000]);
    octree
        .rebuild_tile(TileCoord::new(1, 0, 0), &wall)
        .expect("load wall");
    assert!(!octree.is_point_free(edge));
    assert!(!octree.has_line_of_sight(start, edge, &constraints));
    assert!(!octree.has_line_of_sight(edge, start, &constraints));
}

#[test]
fn time_sliced_job_matches_oneshot_bit_for_bit() {
    let (params, tris) = baffled_cavern();
    let octree = FlightOctree::build(params, &tris).expect("cavern builds");
    let constraints = FlightConstraints::default();
    let start = [5_000, 12_000, 6_000];
    let goal = [59_000, 6_000, 24_000];

    let mut scratch = FlightScratch::default();
    let oneshot = octree
        .find_path(start, goal, &constraints, &mut scratch)
        .expect("oneshot finds cavern route");
    assert_path_clear(&octree, &oneshot, &constraints);

    for budget in [1u32, 5, 16, 64] {
        let mut job = octree
            .start_path_job(start, goal, constraints.clone())
            .expect("job starts");
        let mut slices = 0u32;
        let result = loop {
            slices += 1;
            match job.step(&octree, budget) {
                FlightJobStatus::InProgress { .. } => continue,
                FlightJobStatus::Complete(p) => break p,
                FlightJobStatus::Failed(e) => panic!("budget {budget} failed: {e}"),
            }
        };
        assert_eq!(
            result, oneshot,
            "time-sliced budget {budget} ({slices} slices) diverged from oneshot"
        );
        assert_eq!(result.digest(), oneshot.digest());
    }
}

/// The first straight line tried to a node may cross a no-fly sphere while a longer way around is clear. The
/// refused node must stay reachable from a neighbor that closes later.
#[test]
fn a_blocked_straight_edge_does_not_hide_a_clear_detour() {
    let params = FlightBuildParams {
        tile_voxels: 8,
        agent_radius_mm: 300,
        bounds_min_mm: Some([0; 3]),
        bounds_max_mm: Some([7_999, 5_999, 13_999]),
        ..FlightBuildParams::default()
    };
    let octree = FlightOctree::build(params, &[]).expect("open sky");
    let spheres = [([318, 511, 8_020], 4_272), ([3_255, 4_439, 8_365], 423)];
    let constraints = FlightConstraints {
        no_fly: spheres
            .map(|(center_mm, radius_mm)| NoFlyVolume::Sphere { center_mm, radius_mm })
            .to_vec(),
        ..FlightConstraints::default()
    };
    let (start, goal) = ([2_081, 3_639, 13_982], [2_778, 4_601, 7_053]);
    let path = octree
        .find_path(start, goal, &constraints, &mut FlightScratch::default())
        .expect("the detour is clear");
    assert_path_clear(&octree, &path, &constraints);
    for budget in [1, 3, 100] {
        let mut job = octree
            .start_path_job(start, goal, constraints.clone())
            .expect("job");
        let sliced = loop {
            match job.step(&octree, budget) {
                FlightJobStatus::InProgress { .. } => continue,
                FlightJobStatus::Complete(path) => break path,
                FlightJobStatus::Failed(err) => panic!("budget {budget}: {err}"),
            }
        };
        assert_eq!(sliced, path, "budget {budget}");
    }
}

/// A tile may reach past the last i32 millimeter. Its center must stay on its own side of the world.
#[test]
fn node_centers_past_the_millimeter_range_do_not_wrap() {
    let params = FlightBuildParams {
        voxel_size_mm: 10_000,
        tile_voxels: 64,
        bounds_min_mm: Some([2_147_300_000, 0, 0]),
        bounds_max_mm: Some([i32::MAX, 10_000, 10_000]),
        ..FlightBuildParams::default()
    };
    let octree = FlightOctree::build(params, &[]).expect("one edge tile");
    let slot = octree.tile_slot(TileCoord::new(3355, 0, 0)).expect("edge tile");
    let center = octree
        .node_center_mm(FlightNodeId::pack(slot, 6, 0, 0, 0))
        .expect("root center");
    assert_eq!(center, [i32::MAX, 320_000, 320_000]);

    let params = FlightBuildParams {
        bounds_min_mm: Some([i32::MIN, 0, 0]),
        bounds_max_mm: Some([-2_147_300_000, 10_000, 10_000]),
        ..params
    };
    let octree = FlightOctree::build(params, &[]).expect("one edge tile");
    let slot = octree.tile_slot(TileCoord::new(-3356, 0, 0)).expect("edge tile");
    let center = octree
        .node_center_mm(FlightNodeId::pack(slot, 5, 0, 0, 0))
        .expect("low child center");
    assert_eq!(center[0], i32::MIN);
}

/// No i32 millimeter point lies in such a tile, and its voxel indices do not fit in i32.
#[test]
fn a_tile_coordinate_outside_the_voxel_index_range_is_refused() {
    let mut octree = FlightOctree::empty(FlightBuildParams::default()).expect("empty");
    for coord in [
        TileCoord::new(i32::MAX, 0, 0),
        TileCoord::new(0, i32::MIN, 0),
        TileCoord::new(0, 0, i32::MAX / 32),
    ] {
        let err = octree
            .rebuild_tile(coord, &[])
            .expect_err("outside the index range");
        assert_eq!(err.code(), "nav_flight_invalid_region");
    }
    assert_eq!((octree.tile_count(), octree.revision()), (0, 0));
}

#[test]
fn a_refused_region_rebuild_leaves_the_octree_unchanged() {
    let bounds = FlightBuildParams {
        bounds_min_mm: Some([0; 3]),
        bounds_max_mm: Some([63_999, 31_999, 31_999]),
        ..FlightBuildParams::default()
    };
    let bytes = FlightOctree::build(bounds, &[]).expect("sky").memory_bytes();
    let mut octree = FlightOctree::build(
        FlightBuildParams {
            max_memory_bytes: bytes.max(4096),
            ..bounds
        },
        &[],
    )
    .expect("exact fit");
    let before = octree.clone();
    let mut tris = Vec::new();
    for x in (36_000..60_000).step_by(6_000) {
        push_box(&mut tris, [x, 4_000, 4_000], [x + 1_000, 28_000, 28_000]);
    }
    let err = octree
        .rebuild_region([0; 3], [63_999, 31_999, 31_999], &tris, false)
        .expect_err("the second tile does not fit");
    assert_eq!(err.code(), "nav_flight_memory_budget");
    assert_eq!(octree.revision(), before.revision());
    assert!(octree == before, "a refused rebuild must change nothing");
    assert!(octree.shares_snapshot(&before), "running jobs stay valid");
}

/// Many triangles over many tiles must be refused before the per-tile lists are filled.
#[test]
fn oversized_triangle_bins_are_refused_before_they_are_filled() {
    let params = FlightBuildParams {
        bounds_min_mm: Some([0; 3]),
        bounds_max_mm: Some([3_199_999, 31_999, 3_199_999]),
        ..FlightBuildParams::default()
    };
    let wide = [[0, 0, 0], [0, 0, 3_199_999], [3_199_999, 0, 3_199_999]];
    let too_many = vec![wide; MAX_FLIGHT_BIN_ENTRIES / 10_000 + 1];
    let err = FlightOctree::tile_inputs(params, &too_many).expect_err("too many bin entries");
    assert_eq!(err.code(), "nav_flight_memory_budget");
    let inputs = FlightOctree::tile_inputs(params, &[wide; 4]).expect("a few wide triangles are fine");
    assert_eq!(inputs.len(), 10_000);
}

#[test]
fn vacant_tile_slots_stay_on_the_memory_books() {
    let bounds = FlightBuildParams {
        bounds_min_mm: Some([0; 3]),
        bounds_max_mm: Some([32_000 * 64 - 1, 31_999, 31_999]),
        ..FlightBuildParams::default()
    };
    let mut octree = FlightOctree::build(bounds, &[]).expect("sky");
    let full = octree.memory_bytes();
    let tile = octree.tile(TileCoord::new(0, 0, 0)).expect("tile").memory_bytes();
    let shell = std::mem::size_of::<Option<FlightTile>>();
    for x in 0..32 {
        assert!(octree.remove_tile(TileCoord::new(x, 0, 0)));
    }
    let held = full - 32 * (tile + TILE_ENTRY_BYTES - shell);
    assert_eq!(octree.memory_bytes(), held, "32 vacant slots are still allocated");
    for x in 0..32 {
        octree
            .rebuild_tile(TileCoord::new(x, 0, 0), &[])
            .expect("the slots are reused");
    }
    assert_eq!(octree.memory_bytes(), full);
}

#[test]
fn a_job_step_without_budget_expands_nothing() {
    let (params, tris) = baffled_cavern();
    let octree = FlightOctree::build(params, &tris).expect("cavern");
    let mut job = octree
        .start_path_job(
            [4_000, 6_000, 16_000],
            [60_000, 6_000, 16_000],
            FlightConstraints::default(),
        )
        .expect("job");
    assert!(matches!(
        job.step(&octree, 0),
        FlightJobStatus::InProgress { expansions_done: 0 }
    ));
    assert_eq!(job.expansions(), 0);
    assert!(matches!(job.step(&octree, 1), FlightJobStatus::InProgress { .. }));
    assert_eq!(job.expansions(), 1);
}
