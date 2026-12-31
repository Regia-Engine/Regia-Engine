// SPDX-License-Identifier: MPL-2.0
//! Cavern + city-block 200-flyer volumetric navigation benchmark and end-to-end integration test
//! (ADR-17305).
//!
//! Run the release timing benchmark on a build host with:
//! `cargo test -p regia_nav --release --test flight_bench -- --ignored --nocapture`

use std::time::{Duration, Instant};

use regia_core::math::Vec3;
use regia_nav::det::flight::{FlightJobStatus, FlightScratch, TileCoord};
use regia_nav::det::layers::fnv1a64;
use regia_nav::{
    FlightAgentParams, FlightCrowd, FlightCrowdConfig, FlightNavParams, FlightNoFlyVolume,
    FlightQueryConstraints, FlightQueryQueue, FlightTileCache,
};

fn push_box(tris: &mut Vec<[Vec3; 3]>, lo: Vec3, hi: Vec3) {
    let v = [
        Vec3::new(lo.x, lo.y, lo.z),
        Vec3::new(hi.x, lo.y, lo.z),
        Vec3::new(hi.x, hi.y, lo.z),
        Vec3::new(lo.x, hi.y, lo.z),
        Vec3::new(lo.x, lo.y, hi.z),
        Vec3::new(hi.x, lo.y, hi.z),
        Vec3::new(hi.x, hi.y, hi.z),
        Vec3::new(lo.x, hi.y, hi.z),
    ];
    let faces = [
        [0, 1, 2, 3],
        [5, 4, 7, 6],
        [4, 0, 3, 7],
        [1, 5, 6, 2],
        [4, 5, 1, 0],
        [3, 2, 6, 7],
    ];
    for f in faces {
        tris.push([v[f[0]], v[f[1]], v[f[2]]]);
        tris.push([v[f[0]], v[f[2]], v[f[3]]]);
    }
}

/// Deterministic 512 m × 128 m × 512 m cavern + city-block scene:
/// - Ground slab across the entire 512 × 512 m domain.
/// - West cavern (`X ∈ [0..224] m`): vaulted roof at Y = 34..38 m with 3 wide tunnel mouths
///   opening east toward the city (`Z ∈ [48..112]`, `[224..288]`, `[400..464]`), interior rock
///   pillars, and hanging stalactites.
/// - East city blocks (`X ∈ [240..504] m`): 6 × 10 grid of towers (heights 20 m – 72 m) with
///   streets, alleys, elevated skybridges at Y = 22 m and Y = 38 m, and open sky up to 128 m.
fn build_cavern_city_scene() -> Vec<[Vec3; 3]> {
    let mut tris = Vec::with_capacity(4096);

    // Base ground floor (y = 0..1 m).
    push_box(&mut tris, Vec3::new(0.0, 0.0, 0.0), Vec3::new(512.0, 1.0, 512.0));

    // Cavern roof slab (X = 0..224, Z = 0..512, Y = 34..38 m).
    push_box(
        &mut tris,
        Vec3::new(0.0, 34.0, 0.0),
        Vec3::new(224.0, 38.0, 512.0),
    );

    // Cavern east face wall with 3 large tunnel portals.
    let wall_segments = [(0.0, 48.0), (112.0, 224.0), (288.0, 400.0), (464.0, 512.0)];
    for (z0, z1) in wall_segments {
        push_box(&mut tris, Vec3::new(218.0, 1.0, z0), Vec3::new(224.0, 34.0, z1));
    }

    // Cavern interior pillars & hanging stalactite baffles.
    for ix in 0..5usize {
        for iz in 0..8usize {
            let cx = 24.0 + ix as f32 * 40.0;
            let cz = 28.0 + iz as f32 * 62.0;
            if (ix + iz).is_multiple_of(2) {
                // Full floor-to-ceiling stalagnate column.
                push_box(
                    &mut tris,
                    Vec3::new(cx - 4.0, 1.0, cz - 4.0),
                    Vec3::new(cx + 4.0, 34.0, cz + 4.0),
                );
            } else {
                // Hanging stalactite leaving flight clearance underneath (Y = 1..16 free).
                push_box(
                    &mut tris,
                    Vec3::new(cx - 5.0, 17.0, cz - 5.0),
                    Vec3::new(cx + 5.0, 34.0, cz + 5.0),
                );
            }
        }
    }

    // City blocks: 6 columns (X) × 10 rows (Z) of towers with streets and alleys.
    for bx in 0..6usize {
        for bz in 0..10usize {
            let x0 = 244.0 + bx as f32 * 44.0;
            let z0 = 16.0 + bz as f32 * 48.0;
            let h = 22.0 + ((bx * 7 + bz * 13) % 5) as f32 * 12.0;
            push_box(
                &mut tris,
                Vec3::new(x0, 1.0, z0),
                Vec3::new(x0 + 24.0, h, z0 + 26.0),
            );
            // Skybridge between alternating adjacent towers.
            if bx < 5 && (bx + bz).is_multiple_of(3) {
                let bridge_y = if (bx + bz).is_multiple_of(2) { 20.0 } else { 36.0 };
                push_box(
                    &mut tris,
                    Vec3::new(x0 + 24.0, bridge_y, z0 + 9.0),
                    Vec3::new(x0 + 44.0, bridge_y + 4.0, z0 + 17.0),
                );
            }
        }
    }

    tris
}

fn scene_params() -> FlightNavParams {
    FlightNavParams {
        voxel_size: 1.0,
        tile_voxels: 32,
        agent_radius: 0.5,
        max_memory_bytes: 64 * 1024 * 1024,
        bounds_min: Some(Vec3::new(0.0, 0.0, 0.0)),
        bounds_max: Some(Vec3::new(511.0, 127.0, 511.0)),
        sky_padding: 0.0,
    }
}

fn scene_constraints() -> FlightQueryConstraints {
    FlightQueryConstraints {
        min_altitude: Some(2.0),
        max_altitude: Some(120.0),
        no_fly: vec![
            FlightNoFlyVolume::Cylinder {
                base: Vec3::new(350.0, 0.0, 256.0),
                radius: 16.0,
                height: 120.0,
            },
            FlightNoFlyVolume::Sphere {
                center: Vec3::new(300.0, 56.0, 140.0),
                radius: 12.0,
            },
        ],
        snap_radius: 12.0,
        max_expansions: 32_768,
        ..Default::default()
    }
}

/// Generates 200 deterministic ~500 m cross-map (start, goal) pairs linking the cavern interior
/// and the far city blocks.
fn flyer_pairs_200() -> Vec<(Vec3, Vec3)> {
    let mut pairs = Vec::with_capacity(200);
    for k in 0..200usize {
        let lane = (k % 20) as f32;
        let band = (k / 20) as f32;
        // Start deep in cavern (X = 12..60, Y = 6..14) or high city east (X = 468..500, Y = 12..80).
        let cavern_pt = Vec3::new(
            12.0 + (band * 4.5) % 44.0,
            6.0 + (k % 4) as f32 * 2.5,
            16.0 + lane * 24.5,
        );
        let city_pt = Vec3::new(
            470.0 + (band * 3.0) % 30.0,
            16.0 + (k % 8) as f32 * 8.0,
            496.0 - lane * 24.5,
        );
        if k.is_multiple_of(2) {
            pairs.push((cavern_pt, city_pt));
        } else {
            pairs.push((city_pt, cavern_pt));
        }
    }
    pairs
}

fn percentile(sorted: &[Duration], q: f64) -> Duration {
    let idx = ((sorted.len().saturating_sub(1)) as f64 * q) as usize;
    sorted[idx]
}

#[test]
fn cavern_city_scene_200_flyers_correct_and_deterministic() {
    let tris = build_cavern_city_scene();
    let params = scene_params();
    let cache1 = FlightTileCache::build_parallel(params, &tris, 1).expect("1-thread build");
    let cache4 = FlightTileCache::build_parallel(params, &tris, 4).expect("4-thread build");
    assert_eq!(
        cache1.content_digest(),
        cache4.content_digest(),
        "1-thread and 4-thread builds must yield identical digest"
    );
    assert!(
        cache1.memory_bytes() < 16 * 1024 * 1024,
        "512x128x512 cavern+city SVO should stay compact: {} bytes",
        cache1.memory_bytes()
    );

    let constraints = scene_constraints();
    let pairs = flyer_pairs_200();
    let mut scratch = FlightScratch::with_capacity(2048);

    // Verify a sample of long ~500 m routes cross the cavern mouths, bypass no-fly zones, and
    // never clip any occupied voxel.
    for &(start, goal) in pairs.iter().take(12) {
        let route = cache1
            .find_path_with_scratch(start, goal, &constraints, &mut scratch)
            .expect("500 m cavern-to-city route must succeed");
        assert!(
            route.length >= 400.0,
            "expected ~500 m route, got {}",
            route.length
        );
        for seg in route.waypoints.windows(2) {
            assert!(
                cache1.has_line_of_sight(seg[0], seg[1], &constraints),
                "segment {:?} -> {:?} clipped obstacle or constraint",
                seg[0],
                seg[1]
            );
        }
    }

    // Verify 200 flyers step deterministically in FlightCrowd.
    let mut crowd_a = FlightCrowd::new(FlightCrowdConfig {
        max_agents: 200,
        min_altitude: Some(2.0),
        max_altitude: Some(120.0),
        ..Default::default()
    })
    .expect("crowd a");
    let mut crowd_b = crowd_a.clone();

    let fparams = FlightAgentParams::default();
    let mut route_bytes = Vec::with_capacity(8 * pairs.len());
    for &(start, goal) in &pairs {
        let route = cache1
            .find_path_with_scratch(start, goal, &constraints, &mut scratch)
            .expect("route");
        route_bytes.extend_from_slice(&route.digest.to_le_bytes());
        let id_a = crowd_a.add_agent(route.waypoints[0], fparams).expect("add a");
        let id_b = crowd_b.add_agent(route.waypoints[0], fparams).expect("add b");
        crowd_a.set_route(id_a, &route).expect("set a");
        crowd_b.set_route(id_b, &route).expect("set b");
    }

    for _ in 0..20 {
        crowd_a.step(&cache1);
        crowd_b.step(&cache4);
    }
    assert_eq!(crowd_a.state_digest(), crowd_b.state_digest());
    println!(
        "flight parity octree_digest={:016x} route_digest={:016x} crowd_digest={:016x}",
        cache1.content_digest(),
        fnv1a64(&route_bytes),
        crowd_a.state_digest()
    );

    // Incremental single-tile rebuild inside the city sector.
    let mut inc = cache1.clone();
    let target_tile = TileCoord::new(9, 0, 5);
    let rebuilt = inc.rebuild_tile(target_tile, &tris).expect("rebuild tile");
    assert_eq!(rebuilt.coord, target_tile);
    assert_eq!(
        inc.content_digest(),
        cache1.content_digest(),
        "rebuilding an unchanged tile preserves exact digest"
    );
}

#[test]
#[ignore = "hand-run timing (docs/06 § 9)"]
fn perf_flight_cavern_city_200_flyers() {
    let tris = build_cavern_city_scene();
    let params = scene_params();

    let t0 = Instant::now();
    let cache1 = FlightTileCache::build_parallel(params, &tris, 1).expect("build 1t");
    let build_1t = t0.elapsed();

    let t1 = Instant::now();
    let cache4 = FlightTileCache::build_parallel(params, &tris, 4).expect("build 4t");
    let build_4t = t1.elapsed();
    assert_eq!(cache1.content_digest(), cache4.content_digest());

    let tiles = cache1.tile_count();
    let per_tile_1t_us = build_1t.as_secs_f64() * 1e6 / tiles as f64;
    let per_tile_4t_us = build_4t.as_secs_f64() * 1e6 / tiles as f64;

    println!(
        "flight-bench scene: tris={} tiles={} nodes={} leaf_bricks={} occupied_voxels={} mem_bytes={} ({:.2} MiB) digest={:016x}",
        tris.len(),
        tiles,
        cache1.node_count(),
        cache1.leaf_brick_count(),
        cache1.occupied_voxel_count(),
        cache1.memory_bytes(),
        cache1.memory_bytes() as f64 / (1024.0 * 1024.0),
        cache1.content_digest(),
    );
    println!(
        "flight-bench build: 1t={:.2} ms ({:.1} us/tile) 4t={:.2} ms ({:.1} us/tile)",
        build_1t.as_secs_f64() * 1e3,
        per_tile_1t_us,
        build_4t.as_secs_f64() * 1e3,
        per_tile_4t_us,
    );

    // 1. Incremental single-tile rebuild timing (50 city & cavern tiles).
    let mut inc_cache = cache1.clone();
    let mut tile_rebuild_samples = Vec::with_capacity(50);
    for k in 0..50i32 {
        let coord = TileCoord::new(k % 16, 0, (k * 3) % 16);
        let ts = Instant::now();
        inc_cache.rebuild_tile(coord, &tris).expect("rebuild tile");
        tile_rebuild_samples.push(ts.elapsed());
    }
    tile_rebuild_samples.sort_unstable();
    println!(
        "flight-bench tile_rebuild: n={} p50={:?} p95={:?} p99={:?} max={:?}",
        tile_rebuild_samples.len(),
        percentile(&tile_rebuild_samples, 0.50),
        percentile(&tile_rebuild_samples, 0.95),
        percentile(&tile_rebuild_samples, 0.99),
        tile_rebuild_samples[tile_rebuild_samples.len() - 1],
    );

    // 2. One-shot 500 m path query timing across all 200 pairs (warm scratch).
    let constraints = scene_constraints();
    let pairs = flyer_pairs_200();
    let mut scratch = FlightScratch::with_capacity(4096);
    let mut routes = Vec::with_capacity(pairs.len());
    // Warm up scratch once.
    let _ = cache1
        .find_path_with_scratch(pairs[0].0, pairs[0].1, &constraints, &mut scratch)
        .expect("warmup");

    let mut oneshot_samples = Vec::with_capacity(pairs.len());
    let mut total_len = 0.0f64;
    let mut total_exp = 0u64;
    for &(start, goal) in &pairs {
        let ts = Instant::now();
        let route = cache1
            .find_path_with_scratch(start, goal, &constraints, &mut scratch)
            .expect("500 m route");
        oneshot_samples.push(ts.elapsed());
        total_len += f64::from(route.length);
        total_exp += u64::from(route.expansions);
        routes.push(route);
    }
    oneshot_samples.sort_unstable();
    println!(
        "flight-bench oneshot_500m: n={} avg_len={:.1}m avg_exp={:.1} p50={:?} p95={:?} p99={:?} max={:?}",
        oneshot_samples.len(),
        total_len / pairs.len() as f64,
        total_exp as f64 / pairs.len() as f64,
        percentile(&oneshot_samples, 0.50),
        percentile(&oneshot_samples, 0.95),
        percentile(&oneshot_samples, 0.99),
        oneshot_samples[oneshot_samples.len() - 1],
    );

    // 3. Time-sliced per-frame query queue timing (200 concurrent 500 m queries, budget = 128
    //    expansions/frame, slice = 16 expansions/job).
    let mut queue = FlightQueryQueue::new(16, 1024);
    for (k, &(start, goal)) in pairs.iter().enumerate() {
        queue.submit(k as u64, start, goal, &constraints).expect("submit");
    }
    let mut slice_frame_samples = Vec::new();
    let mut done_count = 0usize;
    while done_count < pairs.len() {
        let ts = Instant::now();
        done_count += queue.tick(&cache1, 128, 16);
        slice_frame_samples.push(ts.elapsed());
        for outcome in queue.drain_completed() {
            assert!(outcome.result.is_ok(), "queued query {} failed", outcome.tag);
            assert_eq!(
                outcome.result.as_ref().expect("queued route"),
                &routes[outcome.tag as usize],
                "queued query {} diverged from one-shot search",
                outcome.tag
            );
        }
    }
    slice_frame_samples.sort_unstable();
    println!(
        "flight-bench time_sliced_queue_200x500m: frames={} p50={:?} p95={:?} p99={:?} max={:?}",
        slice_frame_samples.len(),
        percentile(&slice_frame_samples, 0.50),
        percentile(&slice_frame_samples, 0.95),
        percentile(&slice_frame_samples, 0.99),
        slice_frame_samples[slice_frame_samples.len() - 1],
    );

    // Also measure individual single-job time-sliced step p50/p99 (budget 64 expansions/step).
    let mut single_slice_samples = Vec::new();
    for (index, &(start, goal)) in pairs.iter().take(40).enumerate() {
        let mut job = cache1
            .start_path_job(start, goal, &constraints)
            .expect("start job");
        loop {
            let ts = Instant::now();
            let st = job.step(cache1.octree(), 64);
            single_slice_samples.push(ts.elapsed());
            match st {
                FlightJobStatus::InProgress { .. } => continue,
                FlightJobStatus::Complete(path) => {
                    assert_eq!(path.digest(), routes[index].digest, "sliced query {index}");
                    break;
                }
                FlightJobStatus::Failed(e) => panic!("time-sliced job failed: {e}"),
            }
        }
    }
    single_slice_samples.sort_unstable();
    println!(
        "flight-bench job_slice_64exp: slices={} p50={:?} p95={:?} p99={:?} max={:?}",
        single_slice_samples.len(),
        percentile(&single_slice_samples, 0.50),
        percentile(&single_slice_samples, 0.95),
        percentile(&single_slice_samples, 0.99),
        single_slice_samples[single_slice_samples.len() - 1],
    );

    // 4. Crowd step timing for 200 flyers with 3D ORCA + octree wall planes over 300 steps.
    let mut crowd = FlightCrowd::new(FlightCrowdConfig {
        max_agents: 200,
        min_altitude: Some(2.0),
        max_altitude: Some(120.0),
        ..Default::default()
    })
    .expect("crowd");
    let fparams = FlightAgentParams::default();
    for route in &routes {
        let id = crowd.add_agent(route.waypoints[0], fparams).expect("add");
        crowd.set_route(id, route).expect("route");
    }
    // Warm up reusable buffers.
    for _ in 0..5 {
        crowd.step(&cache1);
    }
    let mut step_samples = Vec::with_capacity(300);
    for _ in 0..300 {
        let ts = Instant::now();
        crowd.step(&cache1);
        step_samples.push(ts.elapsed());
    }
    step_samples.sort_unstable();
    println!(
        "flight-bench crowd_step_200_flyers: steps={} orca_solves={} p50={:?} p95={:?} p99={:?} max={:?} digest={:016x}",
        step_samples.len(),
        crowd.stats().orca_solves,
        percentile(&step_samples, 0.50),
        percentile(&step_samples, 0.95),
        percentile(&step_samples, 0.99),
        step_samples[step_samples.len() - 1],
        crowd.state_digest(),
    );
}
