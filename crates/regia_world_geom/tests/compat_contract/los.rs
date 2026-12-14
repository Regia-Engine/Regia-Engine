// SPDX-License-Identifier: MPL-2.0

//! C10: the line-of-sight, rock, ray-body and profile queries under their fixture values answer a
//! partner game's own arithmetic bit for bit.
//!
//! The oracle is test-only copies of the game's code: the sampled heightfield line of sight, the
//! rock between two points and the radar-through-rock test (with the gallery test it calls), the
//! ground profile of a wave and its cliff test, the ray against a body segment and against a hull
//! ellipsoid, and the shot-eating shield disc. Seeded synthetic scenes run 100 000 cases and every
//! answer is compared by its bits with [`SampledLos`], [`GroundLos`], the terrain sampler's
//! [`LineOfSight`], [`TunnelsState::rock_between`], [`TunnelsState::rock_hidden_within`],
//! [`heights_along`], [`any_step_over`], [`capsule_hit`], [`hull_hit`] and [`sphere_hit`]
//! (ADR-14832, ADR-14919).
//!
//! Edits to the copies (ADR-14874): the game's constants are renamed with an `ORACLE_` prefix;
//! the armed tunnel mesh and the terrain, which the game read from its state, are parameters; the
//! ground profile, inline in the game's wave-path check, is lifted into `oracle_wave_profile` and
//! the cliff test over it into `oracle_terrain_blocks`; the shield test, a loop over the game's
//! shield bodies, is `oracle_shield_blocks` for one body; copies that call the std `f32` min, max
//! or clamp carry a `clippy::disallowed_methods` expectation; code is reformatted.

use regia_detsim::ai::{LineOfSight, SampledLos};
use regia_detsim::math;
use regia_phys_core::query::closed_form::{
    HullHitParams, any_step_over, capsule_hit, heights_along, hull_hit, max_step,
    plan_distance_sq_to_segment, sphere_hit,
};
use regia_phys_core::query::floor::GroundRule;
use regia_world_geom::GroundLos;
use regia_world_geom::compat::ground::CompatFloorQuery;
use regia_world_geom::compat::mesh::TunnelCollisionMesh;
use regia_world_geom::compat::sampler::{FloorSurface, HeightGrid, TerrainSampler};
use regia_world_geom::compat::state::{BODY_REACH_M, ROCK_RADAR_M, TunnelsState};
use regia_world_geom::compat::surface::column;

use super::landing_rays::{Lcg, aim, scene};

const SCENES: u64 = 20;
const CASES_PER_SCENE: u32 = 5_000;

// ---------------------------------------------------------------------------------------------
// The oracle: the partner game's arithmetic, copied for this test.
// ---------------------------------------------------------------------------------------------

const ORACLE_LOS_STEP_M: f32 = 4.0;
const ORACLE_LOS_CLEARANCE_M: f32 = 2.0;
const ORACLE_ROCK_RADAR_M: f32 = 150.0;
const ORACLE_ROCK_RADAR_LIT_M: f32 = 300.0;
const ORACLE_DSD_CLIFF_M: f32 = 8.0;
const ORACLE_DSD_TERRAIN_SAMPLE_M: f32 = 4.0;
const ORACLE_HITSCAN_ASSIST_RAD: f32 = 0.012;
const ORACLE_HITSCAN_HULL_LIFT_M: f32 = 0.75;
const ORACLE_HITSCAN_HULL_HALF_HEIGHT_M: f32 = 1.75;
const ORACLE_SOLAR_SHIELD_RADIUS_M: f32 = 8.0;

fn oracle_los_clear(terrain: Option<&TerrainSampler>, from: [f32; 3], to: [f32; 3]) -> bool {
    let Some(t) = terrain else {
        return true;
    };
    let dx = to[0] - from[0];
    let dz = to[2] - from[2];
    let dist = math::sqrt(dx * dx + dz * dz);
    if dist <= ORACLE_LOS_STEP_M {
        return true;
    }
    let steps = (dist / ORACLE_LOS_STEP_M).ceil() as usize;
    let inv = 1.0 / steps as f32;
    for i in 1..steps {
        let f = i as f32 * inv;
        let x = from[0] + dx * f;
        let z = from[2] + dz * f;
        let line_y = from[1] + (to[1] - from[1]) * f;
        let ground = t.height_at_world(x, z);
        if ground > line_y + ORACLE_LOS_CLEARANCE_M {
            return false;
        }
    }
    true
}

#[expect(
    clippy::disallowed_methods,
    reason = "oracle copy: the game's own f32 min/max/clamp is the arithmetic under test (ADR-14919)"
)]
fn oracle_rock_between(mesh: Option<&TunnelCollisionMesh>, from: [f32; 3], to: [f32; 3]) -> Option<f32> {
    let mesh = mesh?;
    let d = [to[0] - from[0], to[1] - from[1], to[2] - from[2]];
    let mut start = 0.0f32;
    for _ in 0..4 {
        let a = [
            from[0] + d[0] * start,
            from[1] + d[1] * start,
            from[2] + d[2] * start,
        ];
        let t = start + (1.0 - start) * mesh.segment_blocker(a, to)?;
        let hit = [from[0] + d[0] * t, from[1] + d[1] * t, from[2] + d[2] * t];
        if mesh.ceiling_above(hit[0], hit[2], hit[1] - 0.1).is_some() {
            return Some(t);
        }
        start = (t + 1.0e-3).min(1.0);
    }
    None
}

fn oracle_underground(mesh: Option<&TunnelCollisionMesh>, pos: [f32; 3]) -> bool {
    let Some(mesh) = mesh else {
        return false;
    };
    let waist = pos[1] + BODY_REACH_M;
    column(None, Some(mesh), pos[0], pos[2])
        .spans()
        .iter()
        .any(|span| {
            span.floor.surface == FloorSurface::TunnelFloor
                && span.floor.point[1] <= waist
                && span.ceiling.is_some_and(|lid| lid > pos[1])
        })
}

fn oracle_rock_hidden_lit(
    mesh: Option<&TunnelCollisionMesh>,
    viewer: [f32; 3],
    target: [f32; 3],
    target_lit: bool,
) -> bool {
    if mesh.is_none() {
        return false;
    }
    if oracle_underground(mesh, viewer) == oracle_underground(mesh, target) {
        return false;
    }
    let range = if target_lit {
        ORACLE_ROCK_RADAR_LIT_M
    } else {
        ORACLE_ROCK_RADAR_M
    };
    let dx = viewer[0] - target[0];
    let dy = viewer[1] - target[1];
    let dz = viewer[2] - target[2];
    dx * dx + dy * dy + dz * dz > range * range
}

fn oracle_terrain_blocks(samples: &[f32], cliff_m: f32) -> bool {
    samples.windows(2).any(|pair| (pair[1] - pair[0]).abs() > cliff_m)
}

fn oracle_wave_profile(terrain: Option<&TerrainSampler>, origin: [f32; 3], pos: [f32; 3]) -> Vec<f32> {
    let ground_y = |x: f32, z: f32| terrain.map_or(0.0, |terrain| terrain.height_at_world(x, z));
    let dx = pos[0] - origin[0];
    let dz = pos[2] - origin[2];
    let len = math::sqrt(dx * dx + dz * dz);
    let terrain_steps = ((len / ORACLE_DSD_TERRAIN_SAMPLE_M).ceil() as i32).max(1);
    let mut heights = Vec::with_capacity(terrain_steps as usize + 1);
    heights.push(ground_y(origin[0], origin[2]));
    for index in 1..=terrain_steps {
        let t = index as f32 / terrain_steps as f32;
        heights.push(ground_y(origin[0] + dx * t, origin[2] + dz * t));
    }
    heights
}

#[expect(
    clippy::disallowed_methods,
    reason = "oracle copy: the game's own f32 min/max/clamp is the arithmetic under test (ADR-14919)"
)]
fn oracle_ray_segment_hit(
    eye: [f32; 3],
    dir: [f32; 3],
    reach: f32,
    a: [f32; 3],
    b: [f32; 3],
    radius: f32,
) -> Option<f32> {
    let sub = |p: [f32; 3], q: [f32; 3]| [p[0] - q[0], p[1] - q[1], p[2] - q[2]];
    let dot = |p: [f32; 3], q: [f32; 3]| p[0] * q[0] + p[1] * q[1] + p[2] * q[2];
    let d2 = sub(b, a);
    let r = sub(eye, a);
    let e = dot(d2, d2);
    let s_eye = if e > 1.0e-6 {
        (dot(r, d2) / e).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let near = sub(
        eye,
        [a[0] + d2[0] * s_eye, a[1] + d2[1] * s_eye, a[2] + d2[2] * s_eye],
    );
    if dot(near, near) <= radius * radius {
        return None;
    }
    let f = dot(d2, r);
    let c = dot(dir, r);
    let (t, s) = if e <= 1.0e-6 {
        ((-c).clamp(0.0, reach), 0.0)
    } else {
        let bb = dot(dir, d2);
        let denom = e - bb * bb;
        let mut t = if denom > 1.0e-6 {
            ((bb * f - c * e) / denom).clamp(0.0, reach)
        } else {
            0.0
        };
        let mut s = (bb * t + f) / e;
        if s < 0.0 {
            s = 0.0;
            t = (-c).clamp(0.0, reach);
        } else if s > 1.0 {
            s = 1.0;
            t = (bb - c).clamp(0.0, reach);
        }
        (t, s)
    };
    if t <= 0.0 {
        return None;
    }
    let p = [eye[0] + dir[0] * t, eye[1] + dir[1] * t, eye[2] + dir[2] * t];
    let q = [a[0] + d2[0] * s, a[1] + d2[1] * s, a[2] + d2[2] * s];
    let gap = sub(p, q);
    let grown = radius + ORACLE_HITSCAN_ASSIST_RAD * t;
    (dot(gap, gap) <= grown * grown).then_some(t)
}

#[allow(clippy::too_many_arguments)]
fn oracle_ray_hull_hit(
    eye: [f32; 3],
    dir: [f32; 3],
    reach: f32,
    origin: [f32; 3],
    yaw: f32,
    radius: f32,
    half_width: f32,
) -> Option<f32> {
    let centre = [origin[0], origin[1] + ORACLE_HITSCAN_HULL_LIFT_M, origin[2]];
    let rel = [eye[0] - centre[0], eye[1] - centre[1], eye[2] - centre[2]];
    let (sy, cy) = (math::sin(yaw), math::cos(yaw));
    let local = |v: [f32; 3]| [v[0] * cy - v[2] * sy, v[1], v[0] * sy + v[2] * cy];
    let range = math::sqrt(rel[0] * rel[0] + rel[1] * rel[1] + rel[2] * rel[2]);
    let grow = ORACLE_HITSCAN_ASSIST_RAD * range;
    let axes = [
        half_width + grow,
        ORACLE_HITSCAN_HULL_HALF_HEIGHT_M + grow,
        radius + grow,
    ];
    let (e, d) = (local(rel), local(dir));
    let e = [e[0] / axes[0], e[1] / axes[1], e[2] / axes[2]];
    let d = [d[0] / axes[0], d[1] / axes[1], d[2] / axes[2]];
    let ee = e[0] * e[0] + e[1] * e[1] + e[2] * e[2];
    if ee <= 1.0 {
        return None;
    }
    let a = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
    let b = e[0] * d[0] + e[1] * d[1] + e[2] * d[2];
    let disc = b * b - a * (ee - 1.0);
    if a <= 1.0e-9 || disc < 0.0 || b >= 0.0 {
        return None;
    }
    let t = (-b - math::sqrt(disc)) / a;
    (t > 0.0 && t <= reach).then_some(t)
}

fn oracle_distance_sq_xz(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dz = a[2] - b[2];
    dx * dx + dz * dz
}

#[expect(
    clippy::disallowed_methods,
    reason = "oracle copy: the game's own f32 min/max/clamp is the arithmetic under test (ADR-14919)"
)]
fn oracle_distance_sq_xz_point_segment(point: [f32; 3], a: [f32; 3], b: [f32; 3]) -> f32 {
    let (abx, abz) = (b[0] - a[0], b[2] - a[2]);
    let (apx, apz) = (point[0] - a[0], point[2] - a[2]);
    let len_sq = abx * abx + abz * abz;
    let t = if len_sq > 0.0 {
        ((apx * abx + apz * abz) / len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (dx, dz) = (apx - abx * t, apz - abz * t);
    dx * dx + dz * dz
}

/// The shield-disc test of one shield body at `pos` against the shot segment.
fn oracle_shield_blocks(pos: [f32; 3], from: [f32; 3], to: [f32; 3]) -> bool {
    let limit = ORACLE_SOLAR_SHIELD_RADIUS_M * ORACLE_SOLAR_SHIELD_RADIUS_M;
    oracle_distance_sq_xz_point_segment(pos, from, to) <= limit || oracle_distance_sq_xz(pos, to) <= limit
}

fn opt_bits(t: Option<f32>) -> Option<u32> {
    t.map(f32::to_bits)
}

// ---------------------------------------------------------------------------------------------
// The contract.
// ---------------------------------------------------------------------------------------------

#[test]
fn los_matches_oracle() {
    let sampled = SampledLos::compat_fixture();
    let hull = HullHitParams::compat_fixture();
    let mut profile = Vec::new();
    let mut checked = 0u32;
    let (mut blocked, mut split, mut hidden, mut rock) = (0u32, 0u32, 0u32, 0u32);
    let (mut capsule, mut hulls, mut shields, mut cliffs) = (0u32, 0u32, 0u32, 0u32);
    for seed in 0..SCENES {
        let sc = scene(seed);
        let t = Some(&sc.terrain);
        let armed: TunnelsState = TunnelsState::with_mesh(true, sc.mesh.clone());
        let off: TunnelsState = TunnelsState::with_mesh(false, sc.mesh.clone());
        let raw_q = CompatFloorQuery::new(t, Some(&sc.mesh));
        let ground_los = GroundLos {
            floor: &raw_q,
            rule: GroundRule::RawGrid,
            params: sampled,
        };
        let mut rng = Lcg(seed ^ 0x5EED_0C10);
        for case in 0..CASES_PER_SCENE {
            let ctx = format!("seed {seed} case {case}");
            // Half the points sit in the passages' height band, so galleries, walls and lids all come up.
            let point = |rng: &mut Lcg| {
                let x = rng.range(-64.0, 64.0);
                let z = rng.range(-64.0, 64.0);
                let y = if rng.below(2) == 0 {
                    rng.range(-20.5, -1.0)
                } else {
                    sc.terrain.height_at_world(x, z) + rng.range(-4.0, 6.0)
                };
                [x, y, z]
            };
            let from = point(&mut rng);
            let to = point(&mut rng);

            // The sampled heightfield line of sight.
            let want = oracle_los_clear(t, from, to);
            blocked += u32::from(!want);
            assert_eq!(
                sampled.clear(|x, z| sc.terrain.height_at_world(x, z), from, to),
                want,
                "los {ctx}"
            );
            assert_eq!(ground_los.clear(from, to), want, "ground los {ctx}");
            assert_eq!(
                LineOfSight::clear(&sc.terrain, from, to),
                want,
                "sampler los {ctx}"
            );
            assert!(
                SampledLos::compat_fixture().clear_over(|_, _, _| None, from, to),
                "open los {ctx}"
            );

            // Rock between two points, and radar through rock.
            let want = oracle_rock_between(Some(&sc.mesh), from, to);
            rock += u32::from(want.is_some());
            assert_eq!(
                opt_bits(armed.rock_between(from, to)),
                opt_bits(want),
                "rock {ctx}"
            );
            assert_eq!(off.rock_between(from, to), None, "rock off {ctx}");
            for p in [from, to] {
                assert_eq!(
                    armed.underground(p),
                    oracle_underground(Some(&sc.mesh), p),
                    "underground {ctx}"
                );
            }
            for lit in [false, true] {
                let want = oracle_rock_hidden_lit(Some(&sc.mesh), from, to, lit);
                assert_eq!(
                    armed.rock_hidden_lit(from, to, lit, ORACLE_ROCK_RADAR_LIT_M),
                    want,
                    "rock hidden {ctx}"
                );
                let range = if lit {
                    ORACLE_ROCK_RADAR_LIT_M
                } else {
                    ROCK_RADAR_M
                };
                assert_eq!(
                    armed.rock_hidden_within(from, to, range),
                    want,
                    "rock hidden within {ctx}"
                );
                assert!(!off.rock_hidden_within(from, to, range), "rock hidden off {ctx}");
            }
            assert_eq!(
                armed.rock_hidden(from, to),
                oracle_rock_hidden_lit(Some(&sc.mesh), from, to, false),
                "rock hidden unlit {ctx}"
            );
            let near_range = rng.range(1.0, 120.0);
            let in_mesh = oracle_underground(Some(&sc.mesh), from) != oracle_underground(Some(&sc.mesh), to);
            let dx = from[0] - to[0];
            let dy = from[1] - to[1];
            let dz = from[2] - to[2];
            let want = in_mesh && dx * dx + dy * dy + dz * dz > near_range * near_range;
            split += u32::from(in_mesh);
            hidden += u32::from(want);
            assert_eq!(
                armed.rock_hidden_within(from, to, near_range),
                want,
                "rock hidden near {ctx}"
            );

            // The ground profile of a wave and its cliff test.
            let want = oracle_wave_profile(t, from, to);
            heights_along(
                from,
                to,
                ORACLE_DSD_TERRAIN_SAMPLE_M,
                |x, z| sc.terrain.height_at_world(x, z),
                &mut profile,
            );
            assert_eq!(
                profile.iter().map(|y| y.to_bits()).collect::<Vec<_>>(),
                want.iter().map(|y| y.to_bits()).collect::<Vec<_>>(),
                "profile {ctx}"
            );
            let cliff = rng.range(0.5, 12.0);
            for limit in [ORACLE_DSD_CLIFF_M, cliff] {
                let blocks = oracle_terrain_blocks(&want, limit);
                cliffs += u32::from(blocks);
                assert_eq!(any_step_over(&profile, limit), blocks, "cliff {ctx}");
                assert_eq!(max_step(&profile) > limit, blocks, "max step {ctx}");
            }

            // A ray against a body segment and against a hull.
            let eye = from;
            let dir = aim(rng.range(-3.2, 3.2), rng.range(-0.8, 0.8));
            // The copied ray test clamps with `f32::clamp(0, reach)`, which panics below zero, so the
            // oracle domain is `reach >= 0`; `los_known_answers` covers a negative reach.
            let reach = rng.range(0.0, 200.0);
            let along = rng.range(-10.0, 160.0);
            let jitter = |rng: &mut Lcg, r: f32| [rng.range(-r, r), rng.range(-r, r), rng.range(-r, r)];
            let j = jitter(&mut rng, 4.0);
            let a = [
                eye[0] + dir[0] * along + j[0],
                eye[1] + dir[1] * along + j[1],
                eye[2] + dir[2] * along + j[2],
            ];
            let b = if rng.below(8) == 0 {
                a
            } else {
                let k = jitter(&mut rng, 3.0);
                [a[0] + k[0], a[1] + k[1].abs() + 0.5, a[2] + k[2]]
            };
            let radius = rng.range(0.1, 3.0);
            let want = oracle_ray_segment_hit(eye, dir, reach, a, b, radius);
            capsule += u32::from(want.is_some());
            assert_eq!(
                opt_bits(capsule_hit(
                    eye,
                    dir,
                    reach,
                    a,
                    b,
                    radius,
                    ORACLE_HITSCAN_ASSIST_RAD
                )),
                opt_bits(want),
                "capsule {ctx}"
            );
            let yaw = rng.range(-3.2, 3.2);
            let half_width = radius * rng.range(0.3, 1.0);
            let want = oracle_ray_hull_hit(eye, dir, reach, a, yaw, radius + 1.0, half_width);
            hulls += u32::from(want.is_some());
            assert_eq!(
                opt_bits(hull_hit(eye, dir, reach, a, yaw, radius + 1.0, half_width, &hull)),
                opt_bits(want),
                "hull {ctx}"
            );

            // The shield disc against a shot segment.
            let shield = [a[0] + rng.range(-20.0, 20.0), a[1], a[2] + rng.range(-20.0, 20.0)];
            let shot_to = if rng.below(10) == 0 { eye } else { a };
            let want = oracle_shield_blocks(shield, eye, shot_to);
            shields += u32::from(want);
            assert_eq!(
                sphere_hit(shield, ORACLE_SOLAR_SHIELD_RADIUS_M, eye, shot_to),
                want,
                "shield {ctx}"
            );
            assert_eq!(
                plan_distance_sq_to_segment(shield, eye, shot_to).to_bits(),
                oracle_distance_sq_xz_point_segment(shield, eye, shot_to).to_bits(),
                "shield distance {ctx}"
            );
            checked += 1;
        }
    }
    assert_eq!(checked, (SCENES as u32) * CASES_PER_SCENE);
    // Both answers of every query were exercised.
    let total = checked;
    for (name, n, of) in [
        ("blocked los", blocked, total),
        ("one end underground", split, total),
        ("rock hidden", hidden, total),
        ("rock between", rock, total),
        ("capsule hits", capsule, total),
        ("hull hits", hulls, total),
        ("shield blocks", shields, total),
        ("cliffs", cliffs, 2 * total),
    ] {
        assert!(n > of / 200 && n < of - of / 200, "{name}: {n} of {of}");
    }
}

#[test]
fn los_known_answers() {
    // A step profile: a ridge of 2-3 m steps passes an 8 m cliff test; a 12 m step does not.
    assert!(!any_step_over(
        &[0.0, 2.0, 5.0, 8.0, 5.0, 2.0, 0.0],
        ORACLE_DSD_CLIFF_M
    ));
    assert!(any_step_over(&[0.0, 0.0, 12.0, 12.0], ORACLE_DSD_CLIFF_M));
    assert_eq!(max_step(&[0.0, 2.0, 5.0, 8.0, 5.0, 2.0, 0.0]), 3.0);
    assert_eq!(max_step(&[4.0]), 0.0);
    // A shot straight at a 1 m body segment 10 m ahead reports its closest approach, on the axis.
    let shot = |reach: f32| {
        capsule_hit(
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            reach,
            [0.0, 0.0, 10.0],
            [0.0, 2.0, 10.0],
            1.0,
            0.0,
        )
    };
    assert_eq!(shot(50.0), Some(10.0), "closest approach on the axis");
    // Out of reach, and a negative reach, both miss.
    assert_eq!(shot(5.0), None, "short reach");
    assert_eq!(shot(-1.0), None, "negative reach");
    // A shield 5 m off a shot's line eats it; one 9 m off does not.
    assert!(sphere_hit(
        [5.0, 0.0, 10.0],
        8.0,
        [0.0, 0.0, 0.0],
        [0.0, 0.0, 20.0]
    ));
    assert!(!sphere_hit(
        [9.0, 0.0, 10.0],
        8.0,
        [0.0, 0.0, 0.0],
        [0.0, 0.0, 20.0]
    ));
}

#[test]
fn los_layered_sees_along_a_passage_raw_grid_does_not() {
    let terrain =
        TerrainSampler::from_cells(HeightGrid::square(17, vec![800u16; 17 * 17]).expect("grid"), 8.0);
    let mut triangles = Vec::new();
    super::landing_rays::passage(&mut triangles, -30.0, 30.0, 0.0, 3.0, -15.0, 4.0);
    let mesh = TunnelCollisionMesh::new(triangles).welded(Some(&terrain));
    let q = CompatFloorQuery::new(Some(&terrain), Some(&mesh));
    let along = |rule| GroundLos {
        floor: &q,
        rule,
        params: SampledLos::compat_fixture(),
    };
    // Two bodies 50 m apart down the passage, eye height over its floor.
    let (from, to) = ([-25.0, -13.35, 0.0], [25.0, -13.35, 0.0]);
    assert!(
        along(GroundRule::Layered).clear(from, to),
        "the passage floor is under the line"
    );
    assert!(
        !along(GroundRule::RawGrid).clear(from, to),
        "the hill over the passage blocks the raw grid"
    );
    assert!(
        !LineOfSight::clear(&terrain, from, to),
        "the heightfield rule agrees with the raw grid"
    );
    // Over open ground the two rules agree.
    let (high_a, high_b) = ([-25.0, 40.0, 60.0], [25.0, 40.0, 60.0]);
    assert!(along(GroundRule::Layered).clear(high_a, high_b));
    assert!(along(GroundRule::RawGrid).clear(high_a, high_b));
}
