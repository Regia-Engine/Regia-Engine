// SPDX-License-Identifier: MPL-2.0

//! C9: the ballistic landing, ground-ray and arc queries under [`GroundRule::RawGrid`] and their
//! fixture values answer a partner game's own arithmetic bit for bit.
//!
//! The oracle is test-only copies of the game's code: the falling-body landing check and sink brake
//! (the floor is the raw heightfield under the body, or 0 with no terrain), the ground walk of a
//! ray that misses every body, the debris integrator with its drag, the vertical-toss landing speed,
//! the thrown-arc prediction and live step over the outdoor floor, and the shell ground-burst
//! height. Seeded synthetic scenes (a rough heightfield with passages and decks in it) run 100 000
//! arcs, rays and landing checks, and every answer is compared by its bits with the engine's
//! [`ballistic_landing`], [`ground_hit`], [`step_debris`], [`predict_arc_impact`], [`step_arc`] and
//! [`ground_burst`]. `RawGrid` keeps the raw heightfield under a body over a passage: that is the
//! game's behavior and the contract (ADR-14832, ADR-14919); `Layered` is tested apart.
//!
//! Edits to the copies (ADR-14874): the game's constants are renamed with an `ORACLE_` prefix;
//! state the game read from its world (the terrain, the tunnel state, the kit of the falling body)
//! is a parameter; the landing check and sink brake, inline in a longer eject routine, are lifted
//! into `oracle_eject_landing`, and the ground walk of the hit-scan routine into
//! `oracle_hitscan_ground` (which returns a hit flag instead of the game's hit record); the arc
//! prediction and live step take the floor as a closure, as the game's do; the debris drag is
//! inlined from its own function; copies that call the std `f32` min, max or clamp carry a
//! `clippy::disallowed_methods` expectation; code is reformatted.

use regia_detsim::ballistic::{
    ArcBody, ArcParams, ArcPlan, LandingParams, ballistic_landing, clamp_sink, ground_burst, landing_speed,
    predict_arc_impact, step_arc, step_debris, step_per_tick,
};
use regia_detsim::math;
use regia_phys_core::query::closed_form::{GroundHitParams, ground_hit};
use regia_phys_core::query::floor::{FloorQuery, GroundRule};
use regia_world_geom::compat::ground::CompatFloorQuery;
use regia_world_geom::compat::mesh::{TunnelCollisionMesh, TunnelFaceKind, TunnelTriangle};
use regia_world_geom::compat::onfoot::WaistReachFloorQuery;
use regia_world_geom::compat::sampler::{FloorSurface, HeightGrid, TerrainSampler, sample_floor};
use regia_world_geom::compat::state::TunnelsState;

const SCENES: u64 = 20;
const CASES_PER_SCENE: u32 = 5_000;
const DT: f32 = 1.0 / 60.0;

// ---------------------------------------------------------------------------------------------
// The oracle: the partner game's arithmetic, copied for this test.
// ---------------------------------------------------------------------------------------------

const ORACLE_EARTH_G: f32 = 9.81;
const ORACLE_DRAG_PER_M: f32 = 0.002;
const ORACLE_DRAG_REF_AIR: f32 = 1.2;
const ORACLE_EJECT_SINK_M_S: f32 = 4.0;
const ORACLE_EJECT_JETPACK_SINK_M_S: f32 = 1.5;

fn oracle_map_g(g: f32) -> f32 {
    if g.is_finite() && g > 0.0 {
        g
    } else {
        ORACLE_EARTH_G
    }
}

fn oracle_step_debris(mut vel: [f32; 3], g: f32, air: f32, dt: f32) -> [f32; 3] {
    if !(dt.is_finite() && dt > 0.0) {
        return vel;
    }
    vel[1] -= oracle_map_g(g) * dt;
    oracle_apply_drag(&mut vel, air, dt);
    vel
}

fn oracle_step_per_tick(vel: [f32; 3], g: f32, air: f32, dt: f32) -> [f32; 3] {
    if !(dt.is_finite() && dt > 0.0) {
        return vel;
    }
    let m_s = [vel[0] / dt, vel[1] / dt, vel[2] / dt];
    let next = oracle_step_debris(m_s, g, air, dt);
    [next[0] * dt, next[1] * dt, next[2] * dt]
}

#[expect(
    clippy::disallowed_methods,
    reason = "oracle copy: the game's own f32 min/max/clamp is the arithmetic under test (ADR-14919)"
)]
fn oracle_apply_drag(vel: &mut [f32; 3], air: f32, dt: f32) {
    if !air.is_finite() || air <= 0.0 {
        return;
    }
    let speed = math::sqrt(vel[0] * vel[0] + vel[1] * vel[1] + vel[2] * vel[2]);
    if speed < 1.0e-6 {
        return;
    }
    let drop = (ORACLE_DRAG_PER_M * (air / ORACLE_DRAG_REF_AIR) * speed * dt).min(1.0);
    let keep = 1.0 - drop;
    vel[0] *= keep;
    vel[1] *= keep;
    vel[2] *= keep;
}

#[expect(
    clippy::disallowed_methods,
    reason = "oracle copy: the game's own f32 min/max/clamp is the arithmetic under test (ADR-14919)"
)]
fn oracle_landing_speed(launch_up: f32, g: f32, air: f32, dt: f32) -> (f32, f32) {
    let mut y = 0.0f32;
    let mut vel = [0.0, launch_up, 0.0];
    let mut peak = 0.0f32;
    for _ in 0..200_000 {
        let prev_y = y;
        vel = oracle_step_debris(vel, g, air, dt);
        y += vel[1] * dt;
        peak = peak.max(y);
        if vel[1] <= 0.0 && y <= 0.0 && prev_y > 0.0 {
            return ((-vel[1]).max(0.0), peak);
        }
    }
    ((-vel[1]).max(0.0), peak)
}

/// The landing check of a falling body: `(floor, landed, braked vertical speed)`.
fn oracle_eject_landing(
    terrain: Option<&TerrainSampler>,
    pos: [f32; 3],
    vertical_vel: f32,
    jetpack: bool,
) -> (f32, bool, f32) {
    let floor = terrain
        .map(|terrain| terrain.height_at_world(pos[0], pos[2]))
        .unwrap_or(0.0);
    let landing_sink = if jetpack {
        ORACLE_EJECT_JETPACK_SINK_M_S
    } else {
        ORACLE_EJECT_SINK_M_S
    };
    let landed = pos[1] <= floor + 0.35 && vertical_vel >= -landing_sink;
    let sink = landing_sink;
    let braked = if vertical_vel < -sink { -sink } else { vertical_vel };
    (floor, landed, braked)
}

#[expect(
    clippy::disallowed_methods,
    reason = "oracle copy: the game's own f32 min/max/clamp is the arithmetic under test (ADR-14919)"
)]
fn oracle_hitscan_ground(
    terrain: Option<&TerrainSampler>,
    eye: [f32; 3],
    aim: [f32; 3],
    range: f32,
) -> ([f32; 3], u32) {
    let range = range.max(1.0);
    let mut t = 2.0;
    while t <= range {
        let point = [eye[0] + aim[0] * t, eye[1] + aim[1] * t, eye[2] + aim[2] * t];
        if let Some(terrain) = terrain {
            let ground = terrain.height_at_world(point[0], point[2]);
            if point[1] <= ground + 0.15 {
                return ([point[0], ground, point[2]], 1);
            }
        }
        t += 2.0;
    }
    (
        [
            eye[0] + aim[0] * range,
            eye[1] + aim[1] * range,
            eye[2] + aim[2] * range,
        ],
        0,
    )
}

struct OraclePlan {
    origin: [f32; 3],
    vel: [f32; 3],
    floor_y: f32,
    ballistic: bool,
    born_on_floor: bool,
}

struct OracleImpact {
    point: [f32; 3],
    airburst: bool,
    ticks: u32,
}

fn oracle_predict_impact_over(
    plan: &OraclePlan,
    gravity: f32,
    air: f32,
    fuse_s: f32,
    dt: f32,
    floor: impl Fn(f32, f32) -> f32,
) -> OracleImpact {
    if plan.born_on_floor || !plan.ballistic || dt <= 0.0 {
        return OracleImpact {
            point: [plan.origin[0], plan.floor_y, plan.origin[2]],
            airburst: false,
            ticks: 1,
        };
    }
    let g = if gravity.is_finite() && gravity > 0.0 {
        gravity
    } else {
        ORACLE_EARTH_G
    };
    let mut pos = plan.origin;
    let mut vel = plan.vel;
    let steps = ((fuse_s / dt).ceil() as u32).clamp(1, 600);
    for i in 0..steps {
        vel = oracle_step_debris(vel, g, air, dt);
        pos[0] += vel[0] * dt;
        pos[1] += vel[1] * dt;
        pos[2] += vel[2] * dt;
        let ground = floor(pos[0], pos[2]);
        if pos[1] <= ground {
            pos[1] = ground;
            return OracleImpact {
                point: pos,
                airburst: false,
                ticks: i + 1,
            };
        }
    }
    OracleImpact {
        point: pos,
        airburst: true,
        ticks: steps,
    }
}

struct OracleFrag {
    pos: [f32; 3],
    vel: [f32; 3],
    floor_y: f32,
    ballistic: bool,
    born_on_floor: bool,
    impacted: bool,
}

fn oracle_step_frag_over(
    frag: &mut OracleFrag,
    dt: f32,
    gravity: f32,
    air: f32,
    floor: impl Fn(f32, f32) -> f32,
) -> bool {
    if !frag.ballistic || frag.born_on_floor {
        return false;
    }
    let g = if gravity.is_finite() && gravity > 0.0 {
        gravity
    } else {
        ORACLE_EARTH_G
    };
    frag.vel = oracle_step_debris(frag.vel, g, air, dt);
    frag.pos[0] += frag.vel[0] * dt;
    frag.pos[1] += frag.vel[1] * dt;
    frag.pos[2] += frag.vel[2] * dt;
    frag.floor_y = floor(frag.pos[0], frag.pos[2]);
    if frag.pos[1] <= frag.floor_y {
        frag.pos[1] = frag.floor_y;
        frag.vel = [0.0, 0.0, 0.0];
        frag.impacted = true;
        return true;
    }
    false
}

/// The game's ground under a thrown arc: the outdoor floor sample at the arc's position.
fn oracle_arc_floor(terrain: Option<&TerrainSampler>, x: f32, z: f32, hint_y: f32) -> f32 {
    sample_floor(terrain, x, z, hint_y, FloorSurface::Heightfield).point[1]
}

/// The game's shell ground-burst height: the moving floor of the span the shell is in with the
/// passages armed, the raw heightfield (or 0) without.
fn oracle_burst_ground(
    state: &TunnelsState,
    armed: bool,
    terrain: Option<&TerrainSampler>,
    pos: [f32; 3],
) -> f32 {
    if armed {
        state.move_floor(terrain, pos[0], pos[2], pos[1]).point[1]
    } else {
        terrain
            .map(|terrain| terrain.height_at_world(pos[0], pos[2]))
            .unwrap_or(0.0)
    }
}

fn oracle_ground_burst(
    state: &TunnelsState,
    armed: bool,
    terrain: Option<&TerrainSampler>,
    pos: [f32; 3],
    vel: [f32; 3],
) -> bool {
    vel[1] < 0.0 && pos[1] <= oracle_burst_ground(state, armed, terrain, pos)
}

// ---------------------------------------------------------------------------------------------
// Scenes.
// ---------------------------------------------------------------------------------------------

pub(crate) struct Lcg(pub(crate) u64);

impl Lcg {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    /// Uniform in `[lo, hi)`.
    pub(crate) fn range(&mut self, lo: f32, hi: f32) -> f32 {
        let unit = (self.next() & 0x00FF_FFFF) as f32 / 16_777_216.0;
        lo + (hi - lo) * unit
    }

    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn tri(a: [f32; 3], b: [f32; 3], c: [f32; 3], kind: TunnelFaceKind) -> TunnelTriangle {
    TunnelTriangle {
        a,
        b,
        c,
        kind,
        portal: false,
        pilot_only: false,
    }
}

fn quad(out: &mut Vec<TunnelTriangle>, p: [[f32; 3]; 4], kind: TunnelFaceKind) {
    out.push(tri(p[0], p[1], p[2], kind));
    out.push(tri(p[0], p[2], p[3], kind));
}

/// A passage tube along X from `x0` to `x1`, `half_w` wide each side of `z`, floor at `y`, lid
/// `height` over it.
pub(crate) fn passage(
    out: &mut Vec<TunnelTriangle>,
    x0: f32,
    x1: f32,
    z: f32,
    half_w: f32,
    y: f32,
    height: f32,
) {
    let (za, zb) = (z - half_w, z + half_w);
    let top = y + height;
    quad(
        out,
        [[x0, y, za], [x1, y, za], [x1, y, zb], [x0, y, zb]],
        TunnelFaceKind::Floor,
    );
    quad(
        out,
        [[x0, top, za], [x1, top, za], [x1, top, zb], [x0, top, zb]],
        TunnelFaceKind::Ceiling,
    );
    quad(
        out,
        [[x0, y, za], [x1, y, za], [x1, top, za], [x0, top, za]],
        TunnelFaceKind::Wall,
    );
    quad(
        out,
        [[x0, y, zb], [x1, y, zb], [x1, top, zb], [x0, top, zb]],
        TunnelFaceKind::Wall,
    );
}

/// An open deck over `[x0, x1] x [z0, z1]` at `y`.
pub(crate) fn deck(out: &mut Vec<TunnelTriangle>, x0: f32, x1: f32, z0: f32, z1: f32, y: f32) {
    quad(
        out,
        [[x0, y, z0], [x1, y, z0], [x1, y, z1], [x0, y, z1]],
        TunnelFaceKind::Floor,
    );
}

pub(crate) struct Scene {
    pub(crate) terrain: TerrainSampler,
    pub(crate) mesh: TunnelCollisionMesh,
}

pub(crate) fn scene(seed: u64) -> Scene {
    let mut rng = Lcg(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x0BAD_A2C5);
    let side = 33usize;
    let heights: Vec<u16> = (0..side * side).map(|_| 640 + rng.below(160) as u16).collect();
    let grid = HeightGrid::square(side, heights).expect("grid");
    let terrain = TerrainSampler::from_cells(grid, 4.0);
    let mut triangles = Vec::new();
    for _ in 0..2 + rng.below(3) {
        let x0 = rng.range(-60.0, -10.0);
        let x1 = x0 + rng.range(20.0, 70.0);
        let z = rng.range(-50.0, 50.0);
        passage(
            &mut triangles,
            x0,
            x1,
            z,
            rng.range(1.5, 5.0),
            rng.range(-20.0, -6.0),
            rng.range(2.0, 6.0),
        );
    }
    for _ in 0..rng.below(3) {
        let x0 = rng.range(-60.0, 40.0);
        let z0 = rng.range(-60.0, 40.0);
        deck(
            &mut triangles,
            x0,
            x0 + rng.range(4.0, 20.0),
            z0,
            z0 + rng.range(4.0, 20.0),
            rng.range(1.0, 10.0),
        );
    }
    let mesh = TunnelCollisionMesh::new(triangles).welded(Some(&terrain));
    Scene { terrain, mesh }
}

pub(crate) fn bits3(v: [f32; 3]) -> [u32; 3] {
    [v[0].to_bits(), v[1].to_bits(), v[2].to_bits()]
}

/// A unit aim from yaw and pitch, the game's own construction.
pub(crate) fn aim(yaw: f32, pitch: f32) -> [f32; 3] {
    let (sp, cp) = (math::sin(pitch), math::cos(pitch));
    let (sy, cy) = (math::sin(yaw), math::cos(yaw));
    [sy * cp, sp, cy * cp]
}

// ---------------------------------------------------------------------------------------------
// The contract.
// ---------------------------------------------------------------------------------------------

#[test]
fn landing_raw_grid_matches_oracle() {
    let rays = GroundHitParams::compat_fixture();
    let arcs = ArcParams::compat_fixture();
    let mut checked = 0u32;
    for seed in 0..SCENES {
        let sc = scene(seed);
        let t = Some(&sc.terrain);
        let armed: TunnelsState = TunnelsState::with_mesh(true, sc.mesh.clone());
        let raw_q = CompatFloorQuery::new(t, Some(&sc.mesh));
        let bare_q = CompatFloorQuery::new(t, None);
        let armed_q = armed.floor_query(t);
        let waist_q = WaistReachFloorQuery(&armed_q);
        let mut rng = Lcg(seed ^ 0x5EED_0C09);
        for case in 0..CASES_PER_SCENE {
            let ctx = format!("seed {seed} case {case}");
            let x = rng.range(-64.0, 64.0);
            let z = rng.range(-64.0, 64.0);
            let ground = sc.terrain.height_at_world(x, z);

            // The falling-body landing check and the sink brake, both kits.
            let pos = [x, ground + rng.range(-25.0, 3.0), z];
            let vv = rng.range(-12.0, 3.0);
            for jetpack in [false, true] {
                let params = if jetpack {
                    LandingParams::compat_fixture_thrust()
                } else {
                    LandingParams::compat_fixture()
                };
                let (floor, landed, braked) = oracle_eject_landing(t, pos, vv, jetpack);
                let got = ballistic_landing(pos, vv, &raw_q, GroundRule::RawGrid, &params);
                assert_eq!(got.floor_y.to_bits(), floor.to_bits(), "landing floor {ctx}");
                assert_eq!(got.landed, landed, "landing {ctx}");
                assert_eq!(
                    clamp_sink(vv, params.sink_m_s).to_bits(),
                    braked.to_bits(),
                    "sink {ctx}"
                );
                let none = ballistic_landing(
                    pos,
                    vv,
                    &CompatFloorQuery::new(None, None),
                    GroundRule::RawGrid,
                    &params,
                );
                let (floor0, landed0, _) = oracle_eject_landing(None, pos, vv, jetpack);
                assert_eq!(none.floor_y.to_bits(), floor0.to_bits(), "no-terrain floor {ctx}");
                assert_eq!(none.landed, landed0, "no-terrain landing {ctx}");
            }

            // The ground walk of a ray that misses every body.
            let eye = [x, ground + rng.range(0.5, 30.0), z];
            let dir = aim(rng.range(-3.2, 3.2), rng.range(-1.2, 0.4));
            let range = if rng.below(8) == 0 {
                rng.range(-5.0, 2.0)
            } else {
                rng.range(1.0, 160.0)
            };
            let (point, hit) = oracle_hitscan_ground(t, eye, dir, range);
            let got = ground_hit(&raw_q, GroundRule::RawGrid, eye, dir, range, &rays);
            assert_eq!(bits3(got.point), bits3(point), "ground ray point {ctx}");
            assert_eq!(u32::from(got.hit), hit, "ground ray hit {ctx}");

            // The debris integrator, per-tick form and landing speed.
            let g = match rng.below(6) {
                0 => f32::NAN,
                1 => -1.0,
                _ => rng.range(1.0, 25.0),
            };
            let air = match rng.below(5) {
                0 => 0.0,
                1 => f32::INFINITY,
                _ => rng.range(0.0, 2.5),
            };
            let dt = if rng.below(10) == 0 {
                0.0
            } else {
                rng.range(0.005, 0.05)
            };
            let vel = [
                rng.range(-40.0, 40.0),
                rng.range(-40.0, 40.0),
                rng.range(-40.0, 40.0),
            ];
            assert_eq!(
                bits3(step_debris(vel, g, air, dt)),
                bits3(oracle_step_debris(vel, g, air, dt)),
                "step_debris {ctx}"
            );
            let per_tick = [vel[0] * DT, vel[1] * DT, vel[2] * DT];
            assert_eq!(
                bits3(step_per_tick(per_tick, g, air, dt)),
                bits3(oracle_step_per_tick(per_tick, g, air, dt)),
                "step_per_tick {ctx}"
            );
            if case % 50 == 0 {
                let up = rng.range(0.5, 30.0);
                let g = rng.range(1.0, 25.0);
                let (a, b) = landing_speed(up, g, air, DT);
                let (oa, ob) = oracle_landing_speed(up, g, air, DT);
                assert_eq!(
                    (a.to_bits(), b.to_bits()),
                    (oa.to_bits(), ob.to_bits()),
                    "landing_speed {ctx}"
                );
            }

            // A thrown arc: the prediction and the live steps, over the outdoor floor.
            let feet = [x, ground + rng.range(-0.5, 6.0), z];
            let throw = rng.range(2.0, 30.0);
            let v = aim(rng.range(-3.2, 3.2), rng.range(-0.6, 1.3));
            let plan = OraclePlan {
                origin: [feet[0], feet[1] + 1.65, feet[2]],
                vel: [v[0] * throw, v[1] * throw, v[2] * throw],
                floor_y: ground,
                ballistic: rng.below(16) != 0,
                born_on_floor: rng.below(16) == 0,
            };
            let fuse = rng.range(0.1, 4.0);
            let gravity = if rng.below(10) == 0 {
                0.0
            } else {
                rng.range(1.5, 20.0)
            };
            let air = rng.range(0.0, 2.0);
            let step_dt = if rng.below(20) == 0 { 0.0 } else { DT };
            let floor_fn = |fx: f32, fz: f32| oracle_arc_floor(t, fx, fz, feet[1]);
            let want = oracle_predict_impact_over(&plan, gravity, air, fuse, step_dt, floor_fn);
            let arc = ArcPlan {
                origin: plan.origin,
                vel: plan.vel,
                floor_y: plan.floor_y,
                ballistic: plan.ballistic,
                born_on_floor: plan.born_on_floor,
            };
            let got = predict_arc_impact(
                &arc,
                gravity,
                air,
                fuse,
                step_dt,
                &arcs,
                &raw_q,
                GroundRule::RawGrid,
            );
            assert_eq!(bits3(got.point), bits3(want.point), "arc impact {ctx}");
            assert_eq!(
                (got.airburst, got.ticks),
                (want.airburst, want.ticks),
                "arc impact {ctx}"
            );

            let mut frag = OracleFrag {
                pos: plan.origin,
                vel: plan.vel,
                floor_y: plan.floor_y,
                ballistic: plan.ballistic,
                born_on_floor: plan.born_on_floor,
                impacted: false,
            };
            let mut body = ArcBody {
                pos: plan.origin,
                vel: plan.vel,
                floor_y: plan.floor_y,
                ballistic: plan.ballistic,
                born_on_floor: plan.born_on_floor,
                impacted: false,
            };
            for _ in 0..want.ticks.min(600) {
                let a = oracle_step_frag_over(&mut frag, DT, gravity, air, floor_fn);
                let b = step_arc(&mut body, DT, gravity, air, &raw_q, GroundRule::RawGrid);
                assert_eq!(a, b, "arc step {ctx}");
                assert_eq!(bits3(body.pos), bits3(frag.pos), "arc step pos {ctx}");
                assert_eq!(bits3(body.vel), bits3(frag.vel), "arc step vel {ctx}");
                assert_eq!(
                    body.floor_y.to_bits(),
                    frag.floor_y.to_bits(),
                    "arc step floor {ctx}"
                );
                assert_eq!(body.impacted, frag.impacted, "arc step impacted {ctx}");
                if a {
                    break;
                }
            }

            // The shell ground burst: the span floor at body reach armed, the raw ground unarmed.
            let shell = [x, ground + rng.range(-25.0, 4.0), z];
            let shell_vel = [0.0, rng.range(-30.0, 10.0), 0.0];
            assert_eq!(
                ground_burst(shell, shell_vel, &waist_q, GroundRule::Layered),
                oracle_ground_burst(&armed, true, t, shell, shell_vel),
                "armed burst {ctx}"
            );
            assert_eq!(
                waist_q
                    .floor_with_rule([x, z], shell[1], GroundRule::Layered)
                    .map(|s| s.y.to_bits()),
                Some(oracle_burst_ground(&armed, true, t, shell).to_bits()),
                "armed burst floor {ctx}"
            );
            assert_eq!(
                ground_burst(shell, shell_vel, &bare_q, GroundRule::RawGrid),
                oracle_ground_burst(&armed, false, t, shell, shell_vel),
                "unarmed burst {ctx}"
            );
            checked += 1;
        }
    }
    assert_eq!(checked, (SCENES as u32) * CASES_PER_SCENE);
}

// ---------------------------------------------------------------------------------------------
// The layered rule: the fix the compat preset keeps out.
// ---------------------------------------------------------------------------------------------

/// A flat 8 m terrain with one passage under it (floor -15, lid -11) and one open deck over it at
/// 20 m.
fn passage_and_deck() -> (TerrainSampler, TunnelCollisionMesh) {
    let raw = 800u16;
    let terrain = TerrainSampler::from_cells(HeightGrid::square(17, vec![raw; 17 * 17]).expect("grid"), 8.0);
    let mut triangles = Vec::new();
    passage(&mut triangles, -30.0, 30.0, 0.0, 3.0, -15.0, 4.0);
    deck(&mut triangles, -10.0, 10.0, 30.0, 50.0, 20.0);
    let mesh = TunnelCollisionMesh::new(triangles).welded(Some(&terrain));
    (terrain, mesh)
}

#[test]
fn landing_layered_lands_in_the_passage_raw_grid_on_the_ground_over_it() {
    let (terrain, mesh) = passage_and_deck();
    let q = CompatFloorQuery::new(Some(&terrain), Some(&mesh));
    let surface = terrain.height_at_world(0.0, 0.0);
    assert!(surface > -10.0, "the terrain is over the passage lid");
    // A body falling inside the passage, 0.2 m over its floor, sinking slowly.
    let pos = [0.0, -14.8, 0.0];
    let params = LandingParams::compat_fixture();
    let layered = ballistic_landing(pos, -1.0, &q, GroundRule::Layered, &params);
    assert_eq!(layered.floor_y, -15.0);
    assert!(layered.landed);
    // The raw grid reads the hillside over the passage: the body is far under it and "lands".
    let raw = ballistic_landing(pos, -1.0, &q, GroundRule::RawGrid, &params);
    assert_eq!(raw.floor_y, surface);
    assert!(raw.landed);
    // Mid-passage, 2 m over the floor: the layered rule keeps it falling; the raw rule lands it.
    let mid = [0.0, -13.0, 0.0];
    assert!(!ballistic_landing(mid, -1.0, &q, GroundRule::Layered, &params).landed);
    assert!(ballistic_landing(mid, -1.0, &q, GroundRule::RawGrid, &params).landed);
}

#[test]
fn landing_layered_arc_over_a_passage_lands_on_the_passage_floor() {
    let (terrain, mesh) = passage_and_deck();
    let q = CompatFloorQuery::new(Some(&terrain), Some(&mesh));
    // Lobbed along the passage from inside it.
    let plan = ArcPlan {
        origin: [-20.0, -13.0, 0.0],
        vel: [6.0, 1.0, 0.0],
        floor_y: -15.0,
        ballistic: true,
        born_on_floor: false,
    };
    let arcs = ArcParams::compat_fixture();
    let layered = predict_arc_impact(&plan, 9.81, 0.0, 3.0, DT, &arcs, &q, GroundRule::Layered);
    assert!(!layered.airburst);
    assert_eq!(layered.point[1], -15.0);
    let raw = predict_arc_impact(&plan, 9.81, 0.0, 3.0, DT, &arcs, &q, GroundRule::RawGrid);
    assert_eq!(
        raw.ticks, 1,
        "the raw grid puts the passage under the ground at once"
    );
    assert_eq!(raw.point[1], terrain.height_at_world(raw.point[0], raw.point[2]));
}

#[test]
fn landing_layered_ground_ray_hits_the_deck() {
    let (terrain, mesh) = passage_and_deck();
    let q = CompatFloorQuery::new(Some(&terrain), Some(&mesh));
    let params = GroundHitParams::compat_fixture();
    // Shot steeply down from over the deck.
    let eye = [0.0, 40.0, 40.0];
    let dir = [0.0, -1.0, 0.0];
    let layered = ground_hit(&q, GroundRule::Layered, eye, dir, 100.0, &params);
    assert!(layered.hit);
    assert_eq!(layered.point[1], 20.0);
    let raw = ground_hit(&q, GroundRule::RawGrid, eye, dir, 100.0, &params);
    assert!(raw.hit);
    assert_eq!(raw.point[1], terrain.height_at_world(0.0, 40.0));
}

#[test]
fn landing_ground_rule_defaults_to_layered() {
    assert_eq!(GroundRule::default(), GroundRule::Layered);
}
