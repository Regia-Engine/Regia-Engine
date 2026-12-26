// SPDX-License-Identifier: MPL-2.0
//! Unit, scenario, repro and invariance tests for `regia_phys_core::query` (spec 142 § 5).

mod pcg;
mod pcg_range;

use pcg::Rng;
use regia_phys_core::det_math::{DetMath, PortableTrig};
use regia_phys_core::field::{DisplacementField, DisplacementWave, WaveProfile};
use regia_phys_core::geom::TerrainHeight;
use regia_phys_core::geom::height::{DisplacedGrid, GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::tri_index::TriIndex;
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet, SurfaceLimits};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::query::floor::{FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample, GroundRule};
use regia_phys_core::query::layered::{
    EmptySetRule, LayeredGround, LayeredPolicy, ViewSpanParams, combine_fingerprints,
};
use regia_phys_core::query::segment_grid::{
    SegmentGrid, SegmentGridItem, SegmentGridParams, SegmentGridPhase,
};
use regia_phys_core::query::terrain_ray::{
    EntrySphere, RayMarchParams, shape_entry, sphere_entry, terrain_entry, terrain_ray_height,
};
use regia_phys_core::state::{self, DetReader, DetState, DetStateError, DetWriter};

fn partner_layered_fixture() -> LayeredGroundParams {
    LayeredGroundParams {
        walkable_ny: 0.7,
        step_up: 1.0,
        head_clearance: 1.5,
        wall_foot: 0.5,
        wall_radius_min: 0.3,
        wall_radius_max: 4.0,
        cell: 8.0,
        overhead_reach: 80.0,
        lost_depth: 50.0,
        ride_base: 2.0,
        ride_kink: 0.75,
        ride_fall: 500.0,
        shot_step: 2.5,
        shot_max_steps: 2048,
        shot_refine: 12,
        edge_slack: 1e-5,
        overhead_clearance_eps: 0.25,
        head_slop: 1e-3,
        roof_normal_epsilon: 1e-5,
        wall_passes: 2,
        limits: SurfaceLimits {
            max_triangles: 1 << 20,
            max_cells: 1 << 20,
            max_references: 1 << 22,
            max_axis_cells: 1 << 14,
            max_holes: 1 << 14,
            max_hole_vertices: 1 << 21,
        },
    }
}

fn partner_ray_fixture() -> RayMarchParams {
    RayMarchParams {
        step: 2.5,
        max_steps: 2048,
        refine: 12,
        peak_run: 16,
        min_dir_len2: 1e-12,
    }
}

fn partner_segment_grid_fixture() -> SegmentGridParams {
    SegmentGridParams {
        cell: 32.0,
        slack: 1.0,
        max_axis: 256,
        max_span: 64,
        max_query: 256,
    }
}

fn quad(y: f32, x0: f32, x1: f32, z0: f32, z1: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[x0, y, z0], [x1, y, z1], [x1, y, z0]],
        [[x0, y, z0], [x0, y, z1], [x1, y, z1]],
    ]
}

fn flat_grid(cols: usize, rows: usize, spacing: f32, height: f32, mirror_x: bool) -> HeightGrid {
    let frame = GridFrame {
        origin: [0.0, 0.0],
        spacing,
        mirror_x,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    HeightGrid::new(
        frame,
        HeightInterp::Bilinear,
        cols,
        rows,
        vec![height; cols * rows],
    )
    .expect("flat grid")
}

fn hilly_grid(seed: u64) -> HeightGrid {
    let cols = 128;
    let rows = 128;
    let mut rng = Rng::new(seed);
    let mut samples = vec![0.0f32; cols * rows];
    for iz in 0..rows {
        for ix in 0..cols {
            let x = ix as f32 * 5.0;
            let z = iz as f32 * 5.0;
            let hill = 60.0
                + 40.0 * DetMath::sin(&PortableTrig, x * 0.015) * DetMath::cos(&PortableTrig, z * 0.013)
                + 15.0 * DetMath::sin(&PortableTrig, (x + z) * 0.03)
                + rng.f32() * 2.0;
            samples[iz * cols + ix] = hill;
        }
    }
    let frame = GridFrame {
        origin: [-320.0, -320.0],
        spacing: 5.0,
        mirror_x: true,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    HeightGrid::new(frame, HeightInterp::Bilinear, cols, rows, samples).expect("hilly grid")
}

#[test]
fn defaults_are_neutral_not_partner_fixture() {
    assert_ne!(RayMarchParams::default(), partner_ray_fixture());
    assert_ne!(SegmentGridParams::default(), partner_segment_grid_fixture());
    assert_ne!(
        ViewSpanParams::default(),
        ViewSpanParams {
            min_ceiling_gap: 0.5,
            under_terrain_margin: 0.25,
            lower_search_drop: 1.0,
            min_cave_drop: 2.0,
        }
    );
    assert_eq!(GroundRule::default(), GroundRule::Layered);
}

#[test]
fn queries_are_sync_and_do_not_mutate_shared_state() {
    fn assert_sync<T: Sync>() {}
    assert_sync::<LayeredGround<'_, HeightGrid, StaticTriSet>>();
    assert_sync::<SegmentGrid>();
    assert_sync::<SegmentGridPhase>();
}

#[test]
fn shot_march_over_surfaces_passes_over_high_runs_and_matches_step_by_step() {
    let grid = hilly_grid(3);
    let mut tris: Vec<_> = quad(130.0, -100.0, 200.0, -200.0, -50.0).into_iter().collect();
    tris.extend(quad(75.0, 100.0, 260.0, -150.0, 100.0));
    let holes = vec![
        vec![[0.0, -250.0], [120.0, -250.0], [120.0, -140.0], [0.0, -140.0]],
        vec![[-200.0, 0.0], [-40.0, 0.0], [-40.0, 180.0], [-200.0, 180.0]],
    ];
    let params = partner_layered_fixture();
    let surfaces = StaticTriSet::build(&tris, &[], &holes, params).expect("surfaces");
    let ground = LayeredGround::new(&grid, Some(&surfaces), params);

    // Step-by-step reference with peak_run = 1 (never skips).
    let each_step = |p0: [f32; 3], d: [f32; 3]| -> Option<f32> {
        let below = |t: f32| {
            let p = [p0[0] + d[0] * t, p0[1] + d[1] * t, p0[2] + d[2] * t];
            grid.height(p[0], p[2]).is_some_and(|h| p[1] < h) && !surfaces.in_hole(p[0], p[2])
        };
        let over = |t: f32| {
            let p = [p0[0] + d[0] * t, p0[1] + d[1] * t, p0[2] + d[2] * t];
            grid.height(p[0], p[2]).is_none_or(|h| p[1] >= h)
        };
        let mut best = None;
        if over(0.0) {
            let len = DetMath::sqrt(&PortableTrig, d[0] * d[0] + d[1] * d[1] + d[2] * d[2]);
            let raw = (len / params.shot_step).ceil() as usize;
            let steps = raw.clamp(1, params.shot_max_steps as usize);
            let mut prev = 0.0f32;
            for i in 1..=steps {
                let t = i as f32 / steps as f32;
                if below(t) {
                    let (mut lo, mut hi) = (prev, t);
                    for _ in 0..params.shot_refine {
                        let mid = 0.5 * (lo + hi);
                        if below(mid) {
                            hi = mid;
                        } else {
                            lo = mid;
                        }
                    }
                    best = Some(hi);
                    break;
                }
                if !over(t) {
                    break;
                }
                prev = t;
            }
        }
        let mut scratch = Vec::new();
        match (best, surfaces.segment_hit(p0, d, &mut scratch)) {
            (Some(a), Some(b)) => Some(regia_phys_core::float::det_min(a, b)),
            (a, b) => a.or(b),
        }
    };

    let mut rng = Rng::new(5);
    let mut hits = 0usize;
    let no_skip = RayMarchParams {
        peak_run: 1,
        ..partner_ray_fixture()
    };
    for _ in 0..3200 {
        let p0 = [
            rng.f32() * 640.0 - 320.0,
            rng.f32() * 140.0 + 10.0,
            rng.f32() * 640.0 - 320.0,
        ];
        let d = [
            rng.f32() * 400.0 - 200.0,
            rng.f32() * 160.0 - 110.0,
            rng.f32() * 400.0 - 200.0,
        ];
        let want = each_step(p0, d);
        let got = ground.solid_entry(p0, d);
        let got_no_skip = ground.solid_entry_with_params(p0, d, no_skip);
        assert_eq!(
            got.map(f32::to_bits),
            want.map(f32::to_bits),
            "ray {p0:?} + t {d:?}"
        );
        assert_eq!(got.map(f32::to_bits), got_no_skip.map(f32::to_bits));
        hits += usize::from(want.is_some());
    }
    assert!(hits > 500, "expected > 500 hits, got {hits}");
}

#[test]
fn ride_slope_matches_open_ground_on_mirrored_grid_and_ignores_lip() {
    // Mirrored 256x256 grid tilted 0.2 along +x and 0.1 along +z, plateaued at 409.5 m.
    let cols = 256;
    let rows = 256;
    let mut samples = vec![0.0f32; cols * rows];
    let max_h = 409.5f32;
    for z in 0..rows {
        for x in 0..cols {
            let h =
                regia_phys_core::float::det_min(50.0 + 0.2 * x as f32 * 5.0 + 0.1 * z as f32 * 5.0, max_h);
            let stored_x = cols - 1 - x;
            samples[z * cols + stored_x] = (h * 10.0).round() * 0.1;
        }
    }
    let frame = GridFrame {
        origin: [0.0, 0.0],
        spacing: 5.0,
        mirror_x: true,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    let grid = HeightGrid::new(frame, HeightInterp::Bilinear, cols, rows, samples).expect("mirrored grid");
    let params = partner_layered_fixture();
    let p = [400.0, 200.0, 300.0];
    let grad = grid.gradient(p[0], p[2]).expect("grad");
    assert!(
        grad[0].abs() > 0.05 && grad[1].abs() > 0.05,
        "slope flattened: {grad:?}"
    );

    let open = LayeredGround::terrain_only(&grid, params);
    let h = grid.height(p[0], p[2]).expect("height");
    assert_eq!(
        open.ride_gradient(p, h).map(f32::to_bits),
        grad.map(f32::to_bits),
        "open ground must stay bit-exact"
    );

    // A distant roof far from p must not change open ground.
    let cap = [
        [[0.0, 400.0, 0.0], [10.0, 400.0, 10.0], [10.0, 400.0, 0.0]],
        [[0.0, 400.0, 0.0], [0.0, 400.0, 10.0], [10.0, 400.0, 10.0]],
    ];
    let cap_set = StaticTriSet::build(&cap, &[], &[], params).expect("cap");
    let with_cap = LayeredGround::new(&grid, Some(&cap_set), params);
    assert_eq!(
        with_cap.ride_gradient(p, h).map(f32::to_bits),
        grad.map(f32::to_bits),
        "a distant roof changed open ground"
    );

    // Uniform ramp of slope 0.5 along +z: ride_gradient keeps it.
    let ramp = [
        [[0.0, 0.0, 0.0], [40.0, 20.0, 40.0], [40.0, 0.0, 0.0]],
        [[0.0, 0.0, 0.0], [0.0, 20.0, 40.0], [40.0, 20.0, 40.0]],
    ];
    let flat = flat_grid(64, 64, 5.0, 0.0, true);
    let ramp_set = StaticTriSet::build(&ramp, &[], &[], params).expect("ramp");
    let ramp_g = LayeredGround::new(&flat, Some(&ramp_set), params);
    let slope = ramp_g.ride_gradient([20.0, 10.0, 20.0], 10.0);
    assert!(
        slope[0].abs() < 0.05 && (slope[1] - 0.5).abs() < 0.05,
        "ramp slope lost: {slope:?}"
    );

    // Flat deck ending at z = 30: drop-off sample is ignored, slope stays flat.
    let deck = [
        [[0.0, 10.0, 0.0], [40.0, 10.0, 30.0], [40.0, 10.0, 0.0]],
        [[0.0, 10.0, 0.0], [0.0, 10.0, 30.0], [40.0, 10.0, 30.0]],
    ];
    let deck_set = StaticTriSet::build(&deck, &[], &[], params).expect("deck");
    let deck_g = LayeredGround::new(&flat, Some(&deck_set), params);
    let slope = deck_g.ride_gradient([20.0, 10.0, 29.0], 10.0);
    assert!(
        slope[0].abs() < 0.05 && slope[1].abs() < 0.05,
        "lip counted as slope: {slope:?}"
    );
}

// ---------------------------------------------------------------------------
// Minimal kinematic capsule stand-in driving the 6 multi-level surface scenarios
// with run-to-run and Snapshot-restore bit equality checks.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
struct CapsuleStandIn {
    pos: [f32; 3],
    vel: [f32; 3],
    ride_alt: f32,
    radius: f32,
    head_room: f32,
}

impl StateHash for CapsuleStandIn {
    fn hash_into(&self, mix: &mut Mix) {
        self.pos.hash_into(mix);
        self.vel.hash_into(mix);
        self.ride_alt.hash_into(mix);
        self.radius.hash_into(mix);
        self.head_room.hash_into(mix);
    }
}

impl DetState for CapsuleStandIn {
    const STATE_TAG: [u8; 8] = *b"capstand";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        for c in self.pos {
            w.f32(c);
        }
        for c in self.vel {
            w.f32(c);
        }
        w.f32(self.ride_alt);
        w.f32(self.radius);
        w.f32(self.head_room);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            pos: [r.f32()?, r.f32()?, r.f32()?],
            vel: [r.f32()?, r.f32()?, r.f32()?],
            ride_alt: r.f32()?,
            radius: r.f32()?,
            head_room: r.f32()?,
        })
    }
}

impl CapsuleStandIn {
    fn step(&mut self, ground: &LayeredGround<'_, HeightGrid>, cmd_vel_xz: [f32; 2], dt: f32) {
        let from = self.pos;
        let next_x = from[0] + cmd_vel_xz[0] * dt;
        let next_z = from[2] + cmd_vel_xz[1] * dt;

        // Horizontal wall guard via StaticTriSet::wall_near when surfaces are present.
        let blocked = ground.surfaces().is_some_and(|s| {
            let y0 = from[1] + 0.5;
            let y1 = from[1] + self.head_room;
            s.wall_near((from[0], from[2]), (next_x, next_z), y0, y1, self.radius)
        });
        let (x, z) = if blocked {
            self.vel[0] = 0.0;
            self.vel[2] = 0.0;
            (from[0], from[2])
        } else {
            self.vel[0] = cmd_vel_xz[0];
            self.vel[2] = cmd_vel_xz[1];
            (next_x, next_z)
        };

        // Vertical step: fall under gravity until reaching floor_after_motion target altitude.
        let (floor_y, _grad) = ground.floor_after_motion(from, [x, from[1], z]);
        let target_y = floor_y + self.ride_alt;
        let mut y = from[1] + self.vel[1] * dt;
        if y <= target_y {
            y = target_y;
            self.vel[1] = 0.0;
        } else {
            self.vel[1] -= 9.8 * dt;
            y = from[1] + self.vel[1] * dt;
            if y < target_y {
                y = target_y;
                self.vel[1] = 0.0;
            }
        }

        // Clamp under overhead ceiling.
        if let Some(ceil_y) = ground.ceiling_over([x, z], floor_y)
            && y > ceil_y - self.head_room
        {
            y = ceil_y - self.head_room;
            if self.vel[1] > 0.0 {
                self.vel[1] = 0.0;
            }
        }
        self.pos = [x, y, z];
    }
}

/// Build a straight bore tunnel (entry mouth z=400..441, down to y=85 across z=410..460,
/// flat z=460..560, up to y=100 across z=560..610, exit mouth z=579..620) with floor, side walls
/// and roof triangles.
fn straight_bore_surfaces(params: LayeredGroundParams) -> StaticTriSet {
    let x0 = 633.0f32;
    let x1 = 647.0f32;
    let roof_h = 9.0f32;
    let segs: [(f32, f32, f32, f32); 5] = [
        (400.0, 100.0, 410.0, 100.0),
        (410.0, 100.0, 460.0, 85.0),
        (460.0, 85.0, 560.0, 85.0),
        (560.0, 85.0, 610.0, 100.0),
        (610.0, 100.0, 620.0, 100.0),
    ];
    let mut floors = Vec::new();
    let mut walls = Vec::new();
    for &(za, ya, zb, yb) in &segs {
        // Floor quad (upward normal).
        floors.push([[x0, ya, za], [x1, yb, zb], [x1, ya, za]]);
        floors.push([[x0, ya, za], [x0, yb, zb], [x1, yb, zb]]);
        // Roof quad (solid ceiling, downward normal).
        walls.push([
            [x0, ya + roof_h, za],
            [x1, ya + roof_h, za],
            [x1, yb + roof_h, zb],
        ]);
        walls.push([
            [x0, ya + roof_h, za],
            [x1, yb + roof_h, zb],
            [x0, yb + roof_h, zb],
        ]);
        // Left wall at x = x0.
        walls.push([[x0, ya, za], [x0, yb, zb], [x0, yb + roof_h, zb]]);
        walls.push([[x0, ya, za], [x0, yb + roof_h, zb], [x0, ya + roof_h, za]]);
        // Right wall at x = x1.
        walls.push([[x1, ya, za], [x1, ya + roof_h, za], [x1, yb + roof_h, zb]]);
        walls.push([[x1, ya, za], [x1, yb + roof_h, zb], [x1, yb, zb]]);
    }
    let holes = vec![
        vec![[x0, 400.0], [x1, 400.0], [x1, 441.0], [x0, 441.0]],
        vec![[x0, 579.0], [x1, 579.0], [x1, 620.0], [x0, 620.0]],
    ];
    StaticTriSet::build(&floors, &walls, &holes, params).expect("straight bore")
}

fn straight_bore_floor_y(z: f32) -> f32 {
    if z <= 410.0 {
        100.0
    } else if z <= 460.0 {
        100.0 - 15.0 * (z - 410.0) / 50.0
    } else if z <= 560.0 {
        85.0
    } else if z <= 610.0 {
        85.0 + 15.0 * (z - 560.0) / 50.0
    } else {
        100.0
    }
}

fn assert_run_and_snapshot_bit_exact(
    ground: &LayeredGround<'_, HeightGrid>,
    initial: CapsuleStandIn,
    steps: usize,
    split_at: usize,
    cmd_at: impl Fn(usize, &CapsuleStandIn) -> [f32; 2],
) -> CapsuleStandIn {
    let dt = 1.0 / 30.0;
    let mut a = initial;
    let mut b = initial;
    let mut restored_bytes = Vec::new();
    for t in 0..steps {
        let ca = cmd_at(t, &a);
        a.step(ground, ca, dt);
        let cb = cmd_at(t, &b);
        b.step(ground, cb, dt);
        if t + 1 == split_at {
            restored_bytes = state::snapshot(&a, (t + 1) as u64).expect("snapshot");
        }
    }
    assert_eq!(a.state_hash(), b.state_hash(), "run-to-run state hash mismatch");
    for i in 0..3 {
        assert_eq!(a.pos[i].to_bits(), b.pos[i].to_bits());
        assert_eq!(a.vel[i].to_bits(), b.vel[i].to_bits());
    }
    let (tick, mut c): (u64, CapsuleStandIn) = state::restore(&restored_bytes).expect("restore");
    assert_eq!(tick, split_at as u64);
    for t in split_at..steps {
        let cc = cmd_at(t, &c);
        c.step(ground, cc, dt);
    }
    assert_eq!(a.state_hash(), c.state_hash(), "snapshot-restore hash mismatch");
    for i in 0..3 {
        assert_eq!(a.pos[i].to_bits(), c.pos[i].to_bits());
        assert_eq!(a.vel[i].to_bits(), c.vel[i].to_bits());
    }
    a
}

#[test]
fn scenario_1_capsule_drives_through_straight_bore_on_its_floor() {
    let params = partner_layered_fixture();
    let grid = flat_grid(256, 256, 5.0, 100.0, true);
    let bore = straight_bore_surfaces(params);
    let ground = LayeredGround::new(&grid, Some(&bore), params);

    let initial = CapsuleStandIn {
        pos: [640.0, 102.0, 380.0],
        vel: [0.0; 3],
        ride_alt: 2.0,
        radius: 3.0,
        head_room: 1.5,
    };
    let mut deepest = f32::MAX;
    let mut ticks_inside = 0usize;
    let mut body = initial;
    for _ in 0..900 {
        body.step(&ground, [0.0, 10.0], 1.0 / 30.0);
        if body.pos[2] >= 400.0 && body.pos[2] <= 620.0 {
            let expected = straight_bore_floor_y(body.pos[2]) + 2.0;
            assert!(
                body.pos[1] >= expected - 0.05 && body.pos[1] <= expected + 2.0,
                "off bore floor at z={}: y={} expected={expected}",
                body.pos[2],
                body.pos[1]
            );
            if body.pos[2] > 460.0 && body.pos[2] < 560.0 {
                ticks_inside += 1;
                assert!(ground.layer_of_point(body.pos) >= 1);
            }
            deepest = regia_phys_core::float::det_min(deepest, body.pos[1]);
        }
    }
    assert!(ticks_inside > 200, "ticks_inside={ticks_inside}");
    assert!((deepest - 87.0).abs() < 0.2, "deepest={deepest}");
    assert!(body.pos[2] > 640.0 && (body.pos[1] - 102.0).abs() < 0.1);

    assert_run_and_snapshot_bit_exact(&ground, initial, 900, 450, |_, _| [0.0, 10.0]);
}

#[test]
fn scenario_2_capsule_drives_up_ramp_onto_platform() {
    let params = partner_layered_fixture();
    let grid = flat_grid(128, 128, 5.0, 50.0, true);
    // Ramp from z=100 (y=50) to z=140 (y=62), platform from z=140..170 at y=62.
    let mut tris = Vec::new();
    tris.push([[90.0, 50.0, 100.0], [110.0, 62.0, 140.0], [110.0, 50.0, 100.0]]);
    tris.push([[90.0, 50.0, 100.0], [90.0, 62.0, 140.0], [110.0, 62.0, 140.0]]);
    tris.extend(quad(62.0, 85.0, 115.0, 140.0, 170.0));
    let surfaces = StaticTriSet::build(&tris, &[], &[], params).expect("ramp+platform");
    let ground = LayeredGround::new(&grid, Some(&surfaces), params);

    let initial = CapsuleStandIn {
        pos: [100.0, 52.0, 92.0],
        vel: [0.0; 3],
        ride_alt: 2.0,
        radius: 3.0,
        head_room: 1.5,
    };
    let final_body = assert_run_and_snapshot_bit_exact(&ground, initial, 320, 150, |_, b| {
        if b.pos[2] < 155.0 { [0.0, 8.0] } else { [0.0, 0.0] }
    });
    assert!(
        final_body.pos[2] >= 150.0 && final_body.pos[2] <= 165.0,
        "{final_body:?}"
    );
    assert!((final_body.pos[1] - 64.0).abs() < 0.05, "{final_body:?}");
    let sample = ground
        .floor_under([final_body.pos[0], final_body.pos[2]], final_body.pos[1])
        .expect("on platform");
    assert_eq!(sample.kind, FloorKind::Surface);
    assert!((sample.y - 62.0).abs() < 1e-4);
}

#[test]
fn scenario_3_capsule_falls_through_hole_into_cave_and_stays_under_roof() {
    let params = partner_layered_fixture();
    let grid = flat_grid(256, 256, 5.0, 100.0, true);
    let holes = vec![vec![
        [630.0, 630.0],
        [650.0, 630.0],
        [650.0, 650.0],
        [630.0, 650.0],
    ]];
    let cave_floor = quad(70.0, 600.0, 680.0, 600.0, 680.0);
    let surfaces = StaticTriSet::build(&cave_floor, &[], &holes, params).expect("cave");
    let ground = LayeredGround::new(&grid, Some(&surfaces), params);

    let initial = CapsuleStandIn {
        pos: [640.0, 102.0, 640.0],
        vel: [0.0; 3],
        ride_alt: 2.0,
        radius: 3.0,
        head_room: 1.5,
    };
    let final_body = assert_run_and_snapshot_bit_exact(&ground, initial, 300, 140, |t, _| {
        if t < 180 { [0.0, 0.0] } else { [0.0, 8.0] }
    });
    assert!(final_body.pos[2] > 655.0, "did not leave hole: {final_body:?}");
    assert!(
        (final_body.pos[1] - 72.0).abs() < 0.1,
        "snapped to terrain roof: {final_body:?}"
    );
    assert_eq!(ground.layer_of_point(final_body.pos), 1);
    let (vf, vc) = ground.view_span(final_body.pos, 2.0);
    assert!((vf - 70.0).abs() < 1e-3);
    assert!(vc.is_none() || vc.is_some_and(|c| c > 70.5));
}

#[test]
fn scenario_4_walker_walks_down_bore() {
    let params = partner_layered_fixture();
    let grid = flat_grid(256, 256, 5.0, 100.0, true);
    let bore = straight_bore_surfaces(params);
    let ground = LayeredGround::new(&grid, Some(&bore), params);

    let initial = CapsuleStandIn {
        pos: [640.0, 100.0, 395.0],
        vel: [0.0; 3],
        ride_alt: 0.0,
        radius: 0.5,
        head_room: 1.5,
    };
    let final_body = assert_run_and_snapshot_bit_exact(&ground, initial, 900, 400, |_, _| [0.0, 4.0]);
    assert!(
        final_body.pos[2] > 470.0 && final_body.pos[2] < 560.0,
        "{final_body:?}"
    );
    assert!(
        (final_body.pos[1] - 85.0).abs() < 0.05,
        "walks on bore floor: {final_body:?}"
    );
    assert_eq!(ground.layer_of_point(final_body.pos), 2);
}

#[test]
fn scenario_5_bore_walls_keep_capsule_inside_the_bore() {
    let params = partner_layered_fixture();
    let grid = flat_grid(256, 256, 5.0, 100.0, true);
    let bore = straight_bore_surfaces(params);
    let ground = LayeredGround::new(&grid, Some(&bore), params);

    let initial = CapsuleStandIn {
        pos: [640.0, 87.0, 500.0],
        vel: [0.0; 3],
        ride_alt: 2.0,
        radius: 3.0,
        head_room: 1.5,
    };
    let final_body = assert_run_and_snapshot_bit_exact(&ground, initial, 240, 120, |_, _| [6.0, 0.0]);
    assert!(
        final_body.pos[0] < 647.0 - 2.9 && final_body.pos[0] > 643.0,
        "{final_body:?}"
    );
    assert!((final_body.pos[1] - 87.0).abs() < 0.1, "{final_body:?}");
}

#[test]
fn scenario_6_distant_surface_changes_nothing_and_runs_repeat() {
    let params = partner_layered_fixture();
    let grid = flat_grid(256, 256, 5.0, 100.0, true);
    let far_platform = quad(120.0, 80.0, 120.0, 80.0, 120.0);
    let surfaces = StaticTriSet::build(&far_platform, &[], &[], params).expect("far");

    let ground_plain = LayeredGround::terrain_only(&grid, params);
    let ground_with_far = LayeredGround::new(&grid, Some(&surfaces), params);

    let initial = CapsuleStandIn {
        pos: [640.0, 102.0, 640.0],
        vel: [0.0; 3],
        ride_alt: 2.0,
        radius: 3.0,
        head_room: 1.5,
    };
    let plain_end = assert_run_and_snapshot_bit_exact(&ground_plain, initial, 240, 120, |_, _| [4.0, 6.0]);
    let far_end = assert_run_and_snapshot_bit_exact(&ground_with_far, initial, 240, 120, |_, _| [4.0, 6.0]);
    assert_eq!(plain_end.state_hash(), far_end.state_hash());
    for i in 0..3 {
        assert_eq!(plain_end.pos[i].to_bits(), far_end.pos[i].to_bits());
        assert_eq!(plain_end.vel[i].to_bits(), far_end.vel[i].to_bits());
    }
}

// ---------------------------------------------------------------------------
// Ported terrain_ray tests (3 tests).
// ---------------------------------------------------------------------------

fn ridge_grid() -> HeightGrid {
    let cols = 256;
    let rows = 256;
    let mut samples = vec![0.0f32; cols * rows];
    for iz in 10..=14 {
        for ix in 0..cols {
            samples[iz * cols + ix] = 15.0;
        }
    }
    let frame = GridFrame {
        origin: [0.0, 0.0],
        spacing: 5.0,
        mirror_x: true,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    HeightGrid::new(frame, HeightInterp::Bilinear, cols, rows, samples).expect("ridge grid")
}

#[test]
fn terrain_ray_hits_ridge_and_stays_clear_over_open_ground() {
    let grid = ridge_grid();
    let ground = LayeredGround::terrain_only(&grid, partner_layered_fixture());
    let origin = [100.0, 1.0, 4.0];
    let dir = [0.0, 0.0, 1.0];

    let (dist, point) = ground.terrain_ray(origin, dir, 200.0).expect("hits ridge");
    let expect_z = 45.0 + 1.0 / 3.0;
    assert!((point[0] - 100.0).abs() < 1e-3, "point.x = {}", point[0]);
    assert!((point[1] - 1.0).abs() < 1e-3, "point.y = {}", point[1]);
    assert!(
        (point[2] - expect_z).abs() < 0.02,
        "point.z = {}, expected ~{expect_z}",
        point[2]
    );
    assert!((dist - (expect_z - origin[2])).abs() < 0.02, "dist = {dist}");

    // Also matches terrain_ray_height directly bit for bit.
    let (h_dist, h_pt) =
        terrain_ray_height(Some(&grid), origin, dir, 200.0, partner_ray_fixture()).expect("height ray hits");
    assert_eq!(dist.to_bits(), h_dist.to_bits());
    assert_eq!(point.map(f32::to_bits), h_pt.map(f32::to_bits));

    // Short range stops before the ridge.
    assert!(ground.terrain_ray(origin, dir, 35.0).is_none());

    // A high ray passes over the 15 m ridge.
    assert!(ground.terrain_ray([100.0, 20.0, 4.0], dir, 200.0).is_none());

    // A non-unit direction is normalized.
    let (scaled_dist, scaled_point) = ground
        .terrain_ray(origin, [0.0, 0.0, 5.0], 200.0)
        .expect("normalized direction hits");
    assert!((scaled_dist - dist).abs() < 1e-3);
    assert!((scaled_point[2] - point[2]).abs() < 1e-3);
}

#[test]
fn terrain_ray_intersects_flat_ground_when_aimed_downward() {
    let grid = flat_grid(256, 256, 5.0, 0.0, true);
    let ground = LayeredGround::terrain_only(&grid, partner_layered_fixture());
    let origin = [100.0, 10.0, 20.0];

    let (dist, point) = ground
        .terrain_ray(origin, [0.0, -1.0, 1.0], 200.0)
        .expect("hits ground");
    assert!((point[0] - 100.0).abs() < 1e-3);
    assert!(point[1].abs() < 0.02, "point.y = {}", point[1]);
    assert!((point[2] - 30.0).abs() < 0.02, "point.z = {}", point[2]);
    let expected_dist = 10.0 * DetMath::sqrt(&PortableTrig, 2.0);
    assert!((dist - expected_dist).abs() < 0.02, "dist = {dist}");

    // Level ray above flat ground is clear.
    assert!(ground.terrain_ray(origin, [0.0, 0.0, 1.0], 200.0).is_none());

    // None terrain defaults to flat y = 0.
    let (flat_dist, flat_pt) =
        terrain_ray_height::<HeightGrid>(None, origin, [0.0, -1.0, 1.0], 200.0, partner_ray_fixture())
            .expect("none terrain flat");
    assert_eq!(dist.to_bits(), flat_dist.to_bits());
    assert_eq!(point.map(f32::to_bits), flat_pt.map(f32::to_bits));
}

#[test]
fn terrain_ray_rejects_nonpositive_zero_and_nonfinite_inputs() {
    let grid = ridge_grid();
    let ground = LayeredGround::terrain_only(&grid, partner_layered_fixture());
    let origin = [100.0, 1.0, 4.0];
    let dir = [0.0, 0.0, 1.0];
    assert!(ground.terrain_ray(origin, dir, 0.0).is_none());
    assert!(ground.terrain_ray(origin, dir, -10.0).is_none());
    assert!(ground.terrain_ray(origin, dir, f32::NAN).is_none());
    assert!(ground.terrain_ray(origin, dir, f32::INFINITY).is_none());
    assert!(ground.terrain_ray(origin, dir, f32::MAX).is_none());
    assert!(ground.terrain_ray(origin, [0.0, 0.0, 0.0], 200.0).is_none());
    assert!(ground.terrain_ray([f32::NAN, 1.0, 4.0], dir, 200.0).is_none());
    assert!(
        ground
            .terrain_ray(origin, [0.0, f32::INFINITY, 1.0], 200.0)
            .is_none()
    );
    // Invalid RayMarchParams step.
    assert!(
        terrain_entry(
            Some(&grid),
            origin,
            [0.0, 0.0, 100.0],
            RayMarchParams {
                step: 0.0,
                ..RayMarchParams::default()
            }
        )
        .is_none()
    );
}

// ---------------------------------------------------------------------------
// Ported segment_grid tests (2 tests + SegmentGridPhase lifecycle).
// ---------------------------------------------------------------------------

#[test]
fn segment_grid_every_item_a_step_can_touch_is_a_candidate_in_slot_order() {
    let mut rng = Rng::new(7);
    let mut items: Vec<Option<(f32, f32, f32)>> = Vec::new();
    for i in 0..600u32 {
        let x = rng.f32() * 12000.0 - 6000.0;
        let z = rng.f32() * 9000.0 - 4500.0;
        let radius = match i {
            0 => 900.0,
            1..=5 => 0.0,
            6..=9 => -20.0 - rng.f32() * 30.0,
            _ => rng.f32() * 40.0,
        };
        items.push(Some((x, z, radius)));
    }
    // Create slot holes like a generational arena.
    for i in (0..items.len()).step_by(37) {
        items[i] = None;
    }

    let mut revision = 1u64;
    let mut grid = SegmentGrid::new(partner_segment_grid_fixture());
    let mut scratch = Vec::new();
    let (mut grid_steps, mut checked) = (0usize, 0usize);

    fn iter_items(items: &[Option<(f32, f32, f32)>]) -> impl Iterator<Item = SegmentGridItem> + '_ {
        items.iter().enumerate().filter_map(|(i, e)| {
            e.map(|(x, z, r)| SegmentGridItem {
                slot: i as u32,
                x,
                z,
                reach: r,
            })
        })
    }

    for step in 0..4000usize {
        if step == 2000 {
            items.push(Some((10.0, 10.0, 20.0)));
            revision += 1;
        }
        let p0 = [rng.f32() * 12000.0 - 6000.0, 3.0, rng.f32() * 9000.0 - 4500.0];
        let len = if step.is_multiple_of(10) {
            3000.0
        } else {
            rng.f32() * 60.0
        };
        let a = rng.f32() * core::f32::consts::TAU;
        let (sa, ca) = DetMath::sin_cos(&PortableTrig, a);
        let d = [ca * len, rng.f32() * 4.0 - 2.0, sa * len];
        let pad = if step.is_multiple_of(3) { 120.5 } else { 0.5 };
        let Some(found) = grid
            .query_with_build(revision, || iter_items(&items), p0, d, pad, &mut scratch)
            .map(<[u32]>::to_vec)
        else {
            continue;
        };
        grid_steps += 1;
        assert!(found.windows(2).all(|w| w[0] < w[1]), "ascending, no repeats");
        for (slot, entry) in items.iter().enumerate() {
            let Some((x, z, radius)) = *entry else {
                continue;
            };
            if sphere_entry(p0, d, [x, 3.0, z], radius + pad).is_some() {
                checked += 1;
                assert!(
                    found.binary_search(&(slot as u32)).is_ok(),
                    "step {step} lost slot {slot}"
                );
            }
        }
        assert!(
            found
                .iter()
                .all(|&s| items.get(s as usize).and_then(|e| *e).is_some()),
            "only live slots"
        );
    }
    assert!(
        grid_steps > 3000 && checked > 300,
        "{grid_steps} grid steps, {checked} hits checked"
    );
}

#[test]
fn segment_grid_non_finite_step_falls_back_to_full_scan_and_phase_gates() {
    let items = [
        SegmentGridItem {
            slot: 0,
            x: 0.0,
            z: 0.0,
            reach: 5.0,
        },
        SegmentGridItem {
            slot: 1,
            x: f32::NAN,
            z: 0.0,
            reach: 5.0,
        },
    ];
    let mut grid = SegmentGrid::new(partner_segment_grid_fixture());
    let mut scratch = Vec::new();
    grid.build(1, items);
    assert!(
        grid.query([f32::INFINITY, 0.0, 0.0], [0.0; 3], 0.5, &mut scratch)
            .is_none()
    );
    assert!(
        grid.query([500.0, 0.0, 0.0], [0.0; 3], 0.5, &mut scratch)
            .is_some_and(|s| s.contains(&1))
    );
    assert_eq!(
        grid.query([0.0; 3], [0.0; 3], 0.5, &mut scratch),
        Some(&[0u32, 1][..])
    );

    // SegmentGridPhase starts closed, opens cleanly, serves readonly once built, and clones closed.
    let mut phase = SegmentGridPhase::new(partner_segment_grid_fixture());
    assert!(!phase.is_open());
    assert!(
        phase
            .query(1, || items, [0.0; 3], [0.0; 3], 0.5, &mut scratch)
            .is_none()
    );
    phase.open();
    assert!(phase.is_open());
    assert_eq!(
        phase.query(1, || items, [0.0; 3], [0.0; 3], 0.5, &mut scratch),
        Some(&[0u32, 1][..])
    );
    assert_eq!(
        phase.query_readonly(1, [0.0; 3], [0.0; 3], 0.5, &mut scratch),
        Some(&[0u32, 1][..])
    );
    assert!(
        phase
            .query_readonly(2, [0.0; 3], [0.0; 3], 0.5, &mut scratch)
            .is_none()
    );
    let cloned = phase.clone();
    assert!(!cloned.is_open());
    phase.close();
    assert!(
        phase
            .query(1, || items, [0.0; 3], [0.0; 3], 0.5, &mut scratch)
            .is_none()
    );
}

// ---------------------------------------------------------------------------
// Multi-level FloorQuery + P1/P2/P7 repro scenarios.
// ---------------------------------------------------------------------------

#[test]
fn floor_query_multi_level_shaft_tunnel_and_double_deck() {
    let params = LayeredGroundParams::default();
    let grid = flat_grid(64, 64, 4.0, 100.0, false);
    let mut floors = Vec::new();
    // Deep cave floor at y = 60, tunnel floor at y = 85, lower bridge at y = 110, upper bridge at y = 120.
    floors.extend(quad(60.0, 20.0, 80.0, 20.0, 80.0));
    floors.extend(quad(85.0, 20.0, 80.0, 20.0, 80.0));
    floors.extend(quad(110.0, 20.0, 80.0, 20.0, 80.0));
    floors.extend(quad(120.0, 20.0, 80.0, 20.0, 80.0));
    // Low-clearance crawl deck at y = 118.5 (only 1.5 m below upper bridge at 120).
    floors.extend(quad(118.5, 20.0, 80.0, 20.0, 80.0));
    // Vertical shaft hole through terrain at [30..40] x [30..40].
    let holes = vec![vec![[30.0, 30.0], [40.0, 30.0], [40.0, 40.0], [30.0, 40.0]]];
    let surfaces = StaticTriSet::build(&floors, &[], &holes, params).expect("multi-level");
    let ground = LayeredGround::new(&grid, Some(&surfaces), params);

    // Standing on top bridge at y = 120: layer 0, open sky.
    let top = ground.floor_under([50.0, 50.0], 120.2).expect("top deck");
    assert_eq!(top.kind, FloorKind::Surface);
    assert!((top.y - 120.0).abs() < 1e-4);
    assert_eq!(top.layer, 0);
    assert!(matches!(top.hit_id, FloorHitId::Triangle(_)));
    assert_eq!(top.rule, FloorRule::SurfaceInReach);
    assert!(ground.ceiling_over([50.0, 50.0], 120.0).is_none());

    // On terrain at y = 100 under two bridges (110 and 120): layer 2.
    let mid = ground.floor_under([50.0, 50.0], 100.2).expect("terrain");
    assert_eq!(mid.kind, FloorKind::Terrain);
    assert!((mid.y - 100.0).abs() < 1e-4);
    assert_eq!(mid.hit_id, FloorHitId::Terrain);
    assert!(mid.layer >= 2);
    assert_eq!(ground.ceiling_over([50.0, 50.0], 100.0), Some(110.0));

    // In tunnel at y = 85 under terrain + bridges.
    let tun = ground.floor_under([50.0, 50.0], 85.2).expect("tunnel");
    assert_eq!(tun.kind, FloorKind::Surface);
    assert!((tun.y - 85.0).abs() < 1e-4);
    assert!(tun.layer >= 3);
    assert_eq!(ground.ceiling_over([50.0, 50.0], 85.0), Some(100.0));

    // Inside shaft hole at [35, 35], y = 95: terrain is cut out, so floor is tunnel at y = 85!
    let shaft = ground.floor_under([35.0, 35.0], 95.0).expect("shaft tunnel");
    assert_eq!(shaft.kind, FloorKind::Surface);
    assert!((shaft.y - 85.0).abs() < 1e-4);

    // nearest_floor picks the closest vertical deck.
    let near_deep = ground.nearest_floor([50.0, 50.0], 62.0).expect("deep");
    assert!((near_deep.y - 60.0).abs() < 1e-4);

    // rest_floor with hull_clearance = 4.0 skips the 1.5 m crawl deck at 118.5 and lands on 110.0.
    let rest = ground.rest_floor([50.0, 50.0], 119.0, 4.0).expect("rest");
    assert!((rest.y - 110.0).abs() < 1e-4, "expected 110.0, got {}", rest.y);
}

#[test]
fn repro_ground_rule_tie_break_displacement_carry_and_recovery() {
    let params = partner_layered_fixture();
    let grid = flat_grid(64, 64, 5.0, 100.0, false);

    // P1 / P2 repro: tunnel floor at y = 85 under terrain y = 100, plus a deck flush at y = 100.
    let mut tris = Vec::new();
    tris.extend(quad(85.0, 20.0, 80.0, 20.0, 80.0));
    tris.extend(quad(100.0, 100.0, 140.0, 20.0, 80.0));
    let surfaces = StaticTriSet::build(&tris, &[], &[], params).expect("surfaces");
    let ground = LayeredGround::new(&grid, Some(&surfaces), params);

    // GroundRule::RawGrid reads outdoor terrain (100 m); GroundRule::Layered reads tunnel floor (85 m).
    let raw = ground
        .floor_with_rule([50.0, 50.0], 86.0, GroundRule::RawGrid)
        .expect("raw");
    assert_eq!(raw.rule, FloorRule::RawGrid);
    assert!((raw.y - 100.0).abs() < 1e-4);

    let layered = ground
        .floor_with_rule([50.0, 50.0], 86.0, GroundRule::Layered)
        .expect("layered");
    assert_eq!(layered.rule, FloorRule::SurfaceInReach);
    assert!((layered.y - 85.0).abs() < 1e-4);

    // Flush bridge deck at y = 100 wins equal-height tie over terrain at y = 100.
    let tie = ground.floor_under([120.0, 50.0], 100.0).expect("tie");
    assert_eq!(tie.kind, FloorKind::Surface);
    assert_eq!(tie.rule, FloorRule::SurfaceInReach);

    // P7 repro: active displacement wave lifting terrain > step_up carries an open-ground body,
    // but leaves a tunnel body on its static floor.
    let wave = DisplacementWave {
        centre: [170.0, 50.0],
        start_tick: 0,
        dir: None,
        speed: 0.0,
        radius: 50.0,
        max_height: 4.0,
        ramp_up: 0.5,
        ramp_down: 2.0,
        start_offset: 0.0,
        life: 0.0,
        half_width: 25.0,
        start_fade: 0.0,
        profile: WaveProfile::Bell,
        ..DisplacementWave::default()
    };
    let field = DisplacementField::new(15, 30, vec![wave]);
    let displaced = DisplacedGrid {
        grid: &grid,
        field: &field,
    };
    assert!(displaced.displaced());
    let displaced_ground = LayeredGround::new(&displaced, Some(&surfaces), params);
    let lifted_h = displaced.height(180.0, 50.0).expect("lifted");
    assert!(lifted_h > 102.0, "wave should lift more than step_up: {lifted_h}");
    // Body stood on base terrain (y = 100.0), wave raised terrain > 101.0: still stays on terrain!
    let carried = displaced_ground
        .floor_under([180.0, 50.0], 100.0)
        .expect("carried");
    assert_eq!(carried.kind, FloorKind::Terrain);
    assert_eq!(carried.y.to_bits(), lifted_h.to_bits());

    // Lost-depth recovery vs free fall over a hole with nothing underneath.
    let hole_only = StaticTriSet::build(
        &[],
        &[],
        &[vec![[40.0, 40.0], [60.0, 40.0], [60.0, 60.0], [40.0, 60.0]]],
        params,
    )
    .expect("hole");
    let hole_ground = LayeredGround::new(&grid, Some(&hole_only), params);
    // Just below terrain inside hole: free fall -> floor_under is None.
    assert!(hole_ground.floor_under([50.0, 50.0], 80.0).is_none());
    // Below terrain_h - lost_depth (100 - 50 = 50): recovered onto terrain.
    let recovered = hole_ground.floor_under([50.0, 50.0], 40.0).expect("recovered");
    assert_eq!(recovered.kind, FloorKind::Recovered);
    assert_eq!(recovered.rule, FloorRule::LostDepthRecovery);
    assert!((recovered.y - 100.0).abs() < 1e-4);

    // floor_after_motion keeps an above-terrain body pushed into a steep rise on terrain.
    let mut steep_samples = vec![10.0f32; 32 * 32];
    for iz in 0..32 {
        for ix in 10..32 {
            steep_samples[iz * 32 + ix] = 25.0;
        }
    }
    let steep = HeightGrid::new(
        GridFrame {
            origin: [0.0, 0.0],
            spacing: 5.0,
            ..GridFrame::default()
        },
        HeightInterp::Bilinear,
        32,
        32,
        steep_samples,
    )
    .expect("steep");
    let empty_surf = StaticTriSet::build(&[], &[], &[], params).expect("empty");
    // The layered rules are opted in for the set without triangles: under the defaults it would
    // answer like no set at all and report the terrain directly.
    let steep_g = LayeredGround::new(&steep, Some(&empty_surf), params).with_policy(LayeredPolicy {
        empty_set: EmptySetRule::Layered,
        ..LayeredPolicy::REGIA
    });
    // Directly querying at x=55, y=10.5 sees terrain 25 > 10.5 + 1.0 -> free fall sentinel.
    assert!(steep_g.floor([55.0, 10.5, 50.0]).0 < -900.0);
    // After moving from above-terrain (x=40, y=10.5) to (x=55, y=10.5): recovers terrain 25.0!
    let (h_after, _) = steep_g.floor_after_motion([40.0, 10.5, 50.0], [55.0, 10.5, 50.0]);
    assert!((h_after - 25.0).abs() < 1e-4, "h_after={h_after}");
}

// ---------------------------------------------------------------------------
// TriIndex traversal-order invariance on LayeredGround::with_index.
// ---------------------------------------------------------------------------

struct ReversedTriIndex<'a>(&'a StaticTriSet);

impl TriIndex for ReversedTriIndex<'_> {
    fn query_box(&self, lo: [f32; 3], hi: [f32; 3], out: &mut Vec<u32>) {
        self.0.query_box(lo, hi, out);
        out.reverse();
    }

    fn query_column(&self, x: f32, z: f32, out: &mut Vec<u32>) {
        self.0.query_column(x, z, out);
        out.reverse();
    }

    fn any_in_box(&self, lo: [f32; 3], hi: [f32; 3], visit: &mut dyn FnMut(u32) -> bool) -> bool {
        let mut ids = Vec::new();
        self.query_box(lo, hi, &mut ids);
        ids.into_iter().any(visit)
    }
}

#[test]
fn tri_index_reversed_order_invariance_on_layered_ground() {
    let params = LayeredGroundParams::default();
    let grid = hilly_grid(42);
    // Overlapping equal-height triangles with different tilts to stress tie-breaking.
    let mut tris = Vec::new();
    tris.extend(quad(90.0, -50.0, 50.0, -50.0, 50.0));
    tris.push([[-50.0, 90.0, -50.0], [50.0, 90.0, 50.0], [50.0, 90.0, -50.0]]);
    tris.extend(quad(115.0, -40.0, 40.0, -40.0, 40.0));
    let holes = vec![vec![[-20.0, -20.0], [20.0, -20.0], [20.0, 20.0], [-20.0, 20.0]]];
    let surfaces = StaticTriSet::build(&tris, &[], &holes, params).expect("surfaces");

    let forward = LayeredGround::with_index(&grid, &surfaces, &surfaces, params);
    let rev_idx = ReversedTriIndex(&surfaces);
    let reversed = LayeredGround::with_index(&grid, &surfaces, &rev_idx, params);

    let mut rng = Rng::new(99);
    for _ in 0..400 {
        let p = [
            rng.f32() * 140.0 - 70.0,
            rng.f32() * 150.0,
            rng.f32() * 140.0 - 70.0,
        ];
        let d = [
            rng.f32() * 80.0 - 40.0,
            rng.f32() * 60.0 - 30.0,
            rng.f32() * 80.0 - 40.0,
        ];

        assert_eq!(
            forward.floor_under([p[0], p[2]], p[1]).map(|s| s.state_hash()),
            reversed.floor_under([p[0], p[2]], p[1]).map(|s| s.state_hash())
        );
        assert_eq!(
            forward.floor_hit(p).state_hash(),
            reversed.floor_hit(p).state_hash()
        );
        let (fa, ga) = forward.floor(p);
        let (fb, gb) = reversed.floor(p);
        assert_eq!(fa.to_bits(), fb.to_bits());
        assert_eq!(ga.map(f32::to_bits), gb.map(f32::to_bits));
        assert_eq!(
            forward.ride_gradient(p, fa).map(f32::to_bits),
            reversed.ride_gradient(p, fb).map(f32::to_bits)
        );
        assert_eq!(
            forward.solid_entry(p, d).map(f32::to_bits),
            reversed.solid_entry(p, d).map(f32::to_bits)
        );
        let (vfa, vca) = forward.view_span(p, 2.0);
        let (vfb, vcb) = reversed.view_span(p, 2.0);
        assert_eq!(vfa.to_bits(), vfb.to_bits());
        assert_eq!(vca.map(f32::to_bits), vcb.map(f32::to_bits));
        assert_eq!(
            forward.nearest_floor([p[0], p[2]], p[1]).map(|s| s.state_hash()),
            reversed.nearest_floor([p[0], p[2]], p[1]).map(|s| s.state_hash())
        );
        assert_eq!(
            forward
                .rest_floor([p[0], p[2]], p[1], 3.0)
                .map(|s| s.state_hash()),
            reversed
                .rest_floor([p[0], p[2]], p[1], 3.0)
                .map(|s| s.state_hash())
        );
        assert_eq!(
            forward.ceiling_over([p[0], p[2]], p[1]).map(f32::to_bits),
            reversed.ceiling_over([p[0], p[2]], p[1]).map(f32::to_bits)
        );
        assert_eq!(forward.layer_of_point(p), reversed.layer_of_point(p));
    }
}

#[test]
fn shape_entry_sphere_fingerprint_and_snapshot_round_trips() {
    let sphere = EntrySphere {
        centre: [10.0, 2.0, -5.0],
        radius: 3.0,
    };
    let p0 = [0.0, 2.0, -5.0];
    let d = [20.0, 0.0, 0.0];
    let t = shape_entry(&sphere, p0, d, 0.5).expect("hits padded sphere");
    assert_eq!(
        t.to_bits(),
        sphere_entry(p0, d, sphere.centre, sphere.radius + 0.5)
            .expect("sphere_entry")
            .to_bits()
    );
    assert!((t - (10.0 - 3.5) / 20.0).abs() < 1e-5);
    assert_eq!(shape_entry(&sphere, sphere.centre, d, 0.0), Some(0.0));
    assert!(shape_entry(&sphere, [0.0, 20.0, -5.0], d, 0.5).is_none());

    // Fingerprint composition changes when terrain or surfaces fingerprint changes.
    let fp0 = combine_fingerprints(0x1234, None);
    let fp1 = combine_fingerprints(0x1234, Some(0x5678));
    let fp2 = combine_fingerprints(0x1235, Some(0x5678));
    assert_ne!(fp0, fp1);
    assert_ne!(fp1, fp2);

    // Snapshot + StateHash round-trips.
    let sample = FloorSample {
        y: 42.5,
        normal: [0.0, 1.0, 0.0],
        kind: FloorKind::Surface,
        layer: 2,
        hit_id: FloorHitId::Triangle(17),
        rule: FloorRule::SurfaceInReach,
    };
    let bytes = state::snapshot(&sample, 7).expect("snap sample");
    let (tick, back): (u64, FloorSample) = state::restore(&bytes).expect("restore sample");
    assert_eq!(tick, 7);
    assert_eq!(sample, back);
    assert_eq!(sample.state_hash(), back.state_hash());

    for rule in [GroundRule::RawGrid, GroundRule::Layered] {
        let b = state::snapshot(&rule, 1).expect("snap rule");
        let (_, r): (u64, GroundRule) = state::restore(&b).expect("restore rule");
        assert_eq!(rule, r);
        assert_eq!(rule.state_hash(), r.state_hash());
    }

    let rmp = RayMarchParams::default();
    let b = state::snapshot(&rmp, 2).expect("snap rmp");
    let (_, rmp_back): (u64, RayMarchParams) = state::restore(&b).expect("restore rmp");
    assert_eq!(rmp, rmp_back);
    assert_eq!(rmp.state_hash(), rmp_back.state_hash());

    let vsp = ViewSpanParams::default();
    let b = state::snapshot(&vsp, 3).expect("snap vsp");
    let (_, vsp_back): (u64, ViewSpanParams) = state::restore(&b).expect("restore vsp");
    assert_eq!(vsp, vsp_back);
    assert_eq!(vsp.state_hash(), vsp_back.state_hash());

    let sgp = SegmentGridParams::default();
    let b = state::snapshot(&sgp, 4).expect("snap sgp");
    let (_, sgp_back): (u64, SegmentGridParams) = state::restore(&b).expect("restore sgp");
    assert_eq!(sgp, sgp_back);
    assert_eq!(sgp.state_hash(), sgp_back.state_hash());

    let b = state::snapshot(&sphere, 5).expect("snap sphere");
    let (_, sph_back): (u64, EntrySphere) = state::restore(&b).expect("restore sphere");
    assert_eq!(sphere, sph_back);
    assert_eq!(sphere.state_hash(), sph_back.state_hash());
}
