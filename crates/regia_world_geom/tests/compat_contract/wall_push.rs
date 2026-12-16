// SPDX-License-Identifier: MPL-2.0

//! C11: the disc wall push mover ([`DiscWallPush`]) under its fixture values against reference copies
//! of the partner game's hull ground step, passage confine, kinematic ground pass, hull slide and pace
//! clamp.
//!
//! The reference copies below are written with the plain `f32` methods in the operation order of
//! the game's code; the mover must give the same position and velocity bits on 100 000 seeded steps
//! over synthetic passages (walls, a thin inner wall, a raised floor with risers, low ceilings, a
//! mouth onto open ground and hulls too wide for the passage). The mesh queries themselves
//! (floor, wall band push, lid) are pinned by C6 and `tests/mesh_bits.rs`; the copies call them.
//!
//! Inputs keep the hull radius finite and positive: the game took any radius, the compat layer
//! rejects a radius outside the size contract of
//! [`regia_world_geom::compat::state::validate_hull_size`] (a hull of unknown size never fits).
//!
//! A failure is a Regia bug: the game's behaviour is the contract. Changing an expected value is a
//! product decision under ADR-14832 and needs a version bump.

#![allow(
    clippy::disallowed_methods,
    reason = "the reference copies use the plain float methods on purpose: the mover must match them bit for bit"
)]

use regia_phys_core::linalg::Vec3;
use regia_phys_core::motion::{BoundsRule, MoveLimits, SlideBody, SlideMover};
use regia_world_geom::compat::hover_ground::{NoGroundDelta, sample_move_floor};
use regia_world_geom::compat::mesh::{
    TunnelCollisionMesh, TunnelFaceKind, TunnelTriangle, separate_disc_from_walls_band, synthetic_gallery,
};
use regia_world_geom::compat::sampler::{FloorSurface, HEIGHT_METERS_PER_COUNT, HeightGrid, TerrainSampler};
use regia_world_geom::compat::state::TunnelsState;
use regia_world_geom::compat::wall_push::{
    CompatSlideGround, DiscWallPush, DiscWallPushParams, GroundPassParams, KinematicGround, WallPushBody,
    crest_clamp, fits_passage, ground_pass, hull_slide, hull_slide_tangent, pace_clamp,
};

const STEPS: usize = 100_000;

fn v3(a: [f32; 3]) -> Vec3 {
    Vec3::new(a[0], a[1], a[2])
}
const SCENES: usize = 40;

// ---------------------------------------------------------------------------------------------
// Reference copies (plain f32 methods, the game's operation order; fixture values inline).
// ---------------------------------------------------------------------------------------------

/// The reference copies. Textual edits to the copied code: identifiers renamed to generic ones; the
/// game's tuning constants are the named `const`s here; its world and body records are [`Scene`]
/// and [`WallPushBody`]; the floor, span and wall-band queries call the compat layer's public
/// functions (`sample_move_floor`, `TunnelsState::move_floor`, `TunnelsState::body_support`,
/// `separate_disc_from_walls_band`); the hull-fit check keeps only the passage width (the size
/// contract lies outside the C11 inputs); each piece is a free function taking its inputs as
/// parameters; reformatted.
#[allow(
    clippy::collapsible_if,
    reason = "the reference copies keep the nesting of the copied code"
)]
mod oracle {
    use super::*;

    pub const LEDGE_M: f32 = 0.75;
    pub const HULL_WALL_M: f32 = 2.5;
    pub const PASSAGE_MAX_M: f32 = 22.0;
    pub const LID_GAP_M: f32 = 2.5;
    pub const KINEMATIC_FALL_M: f32 = 0.5;
    pub const CREST_AIR_M: f32 = 1.8;
    pub const STEP_DOWN_M: f32 = 0.55;
    pub const SLIDE_KEEP: f32 = 0.6;

    pub fn hull_fits(radius: f32) -> bool {
        radius * 2.0 <= PASSAGE_MAX_M
    }

    pub fn hold_xz(radius: f32, on_tunnel: bool, pos: [f32; 2], last: Option<[f32; 2]>) -> Option<[f32; 2]> {
        if hull_fits(radius) || !on_tunnel {
            return None;
        }
        Some(last.unwrap_or(pos))
    }

    fn armed(w: &Scene) -> bool {
        w.tunnels.enabled && w.tunnels.mesh.is_some()
    }

    fn floor(w: &Scene, x: f32, z: f32, body_y: f32) -> f32 {
        sample_move_floor(Some(&w.terrain), &w.tunnels, &NoGroundDelta, x, z, body_y)
    }

    fn on_tunnel(w: &Scene, x: f32, z: f32, y: f32) -> bool {
        w.tunnels.move_floor(Some(&w.terrain), x, z, y).surface == FloorSurface::TunnelFloor
    }

    pub fn confine(w: &Scene, pos: [f32; 3], floor_y: f32, radius: f32) -> Option<[f32; 3]> {
        let mesh = w.tunnels.mesh.as_ref()?;
        if !hull_fits(radius) {
            return None;
        }
        let span = w.tunnels.body_support(Some(&w.terrain), pos[0], pos[2], pos[1]);
        if span.floor.surface != FloorSurface::TunnelFloor && span.ceiling.is_none() {
            return None;
        }
        let radius = radius.clamp(0.3, 6.0);
        let [x, z] = separate_disc_from_walls_band(
            mesh,
            pos[0],
            pos[2],
            radius,
            floor_y + 0.5,
            pos[1].max(floor_y) + 2.0,
        );
        let y = match w.tunnels.body_support(Some(&w.terrain), x, z, pos[1]).ceiling {
            Some(lid) if pos[1] <= lid => pos[1].min(lid - LID_GAP_M).max(floor_y),
            _ => pos[1],
        };
        Some([x, y, z])
    }

    /// The hull ground step, the crest clamp and the passage confine of one tick, in source order.
    pub fn hull_step(
        w: &Scene,
        b: &mut WallPushBody,
        last: Option<[f32; 3]>,
        crest: Option<f32>,
        radius: f32,
    ) -> f32 {
        let hint_y = b.position[1];
        let altitude = b.altitude;
        let prev_floor = hint_y - altitude;
        let mut floor_y = floor(w, b.position[0], b.position[2], hint_y);
        if floor_y - hint_y > HULL_WALL_M {
            if let Some(last) = last {
                floor_y = floor(w, last[0], last[2], hint_y);
                b.position[0] = last[0];
                b.position[2] = last[2];
                b.velocity[0] = 0.0;
                b.velocity[2] = 0.0;
            }
        }
        if armed(w) {
            let pos = b.position;
            let on = on_tunnel(w, pos[0], pos[2], hint_y);
            let last_xz = last.map(|p| [p[0], p[2]]);
            if let Some(hold) = hold_xz(radius, on, [pos[0], pos[2]], last_xz) {
                b.position[0] = hold[0];
                b.position[2] = hold[1];
                b.velocity[0] = 0.0;
                b.velocity[2] = 0.0;
                floor_y = floor(w, hold[0], hold[1], hint_y);
            }
        }
        if (floor_y - prev_floor).abs() > LEDGE_M {
            let lifted = (hint_y - floor_y).max(0.0);
            b.altitude = lifted;
            b.prev_terrain = Some(floor_y);
            if lifted == 0.0 {
                b.velocity[1] = b.velocity[1].max(0.0);
            }
            b.position[1] = floor_y + lifted;
        } else {
            b.position[1] = floor_y + b.altitude;
        }
        if let Some(ceiling) = crest {
            if b.altitude > ceiling {
                b.altitude = ceiling;
                b.velocity[1] = b.velocity[1].min(0.0);
                b.position[1] = floor_y + ceiling;
            }
        }
        // The passage confine.
        if !armed(w) {
            return floor_y;
        }
        let pos = b.position;
        if !hull_fits(radius) {
            let on = on_tunnel(w, pos[0], pos[2], pos[1]);
            let last_xz = last.map(|p| [p[0], p[2]]);
            if let Some(hold) = hold_xz(radius, on, [pos[0], pos[2]], last_xz) {
                b.position[0] = hold[0];
                b.position[2] = hold[1];
                b.velocity[0] = 0.0;
                b.velocity[2] = 0.0;
            }
            return floor_y;
        }
        let Some(at) = confine(w, pos, floor_y, radius) else {
            return floor_y;
        };
        b.position[0] = at[0];
        b.position[2] = at[2];
        if at[1] < pos[1] {
            b.position[1] = at[1];
            b.altitude = at[1] - floor_y;
            b.velocity[1] = b.velocity[1].min(0.0);
        }
        floor_y
    }

    /// The ground pass of a body the hover chain did not ground (kinematic movers, bodies on foot).
    pub fn kinematic(b: &mut WallPushBody, g: &KinematicGround) {
        let hint_y = b.position[1];
        let altitude = b.altitude;
        let prev_floor = hint_y - altitude;
        let floor_y = g.floor_y;
        let pilot_drop = g.on_foot && !g.jet_air && floor_y < prev_floor - STEP_DOWN_M;
        if g.armed && !g.hover_driven && floor_y < prev_floor - LEDGE_M {
            let y = (floor_y + altitude).max(hint_y - KINEMATIC_FALL_M);
            b.altitude = y - floor_y;
            b.position[1] = y;
        } else if pilot_drop
            || (g.hover_driven && (g.armed || g.jet_air) && (floor_y - prev_floor).abs() > LEDGE_M)
        {
            let lifted = (hint_y - floor_y).max(0.0);
            b.altitude = lifted;
            b.prev_terrain = Some(floor_y);
            if lifted == 0.0 {
                b.velocity[1] = b.velocity[1].max(0.0);
            }
            b.position[1] = floor_y + lifted;
        } else {
            let mut altitude = altitude;
            if !g.hover_driven && !g.on_foot && g.bleeds {
                let rest = g.rest_altitude_m;
                if altitude > rest + 0.02 {
                    altitude = (altitude - KINEMATIC_FALL_M).max(rest);
                    b.altitude = altitude;
                }
            }
            b.position[1] = floor_y + altitude;
        }
    }

    pub fn crest(b: &mut WallPushBody, floor_y: f32, rest_altitude: f32) {
        let ceiling = rest_altitude + CREST_AIR_M;
        if b.altitude > ceiling {
            b.altitude = ceiling;
            b.velocity[1] = b.velocity[1].min(0.0);
            b.position[1] = floor_y + ceiling;
        }
    }

    pub fn hull_slide(v: &mut [f32; 3], nx: f32, nz: f32, blocked: f32, bias: f32) {
        let (tx, tz) = (-nz, nx);
        let along = v[0] * tx + v[2] * tz;
        let sign = if along.abs() > 0.05 { along.signum() } else { bias };
        let kept = SLIDE_KEEP * blocked;
        let target = sign * (along * along + kept * kept).sqrt();
        let delta = target - along;
        v[0] += tx * delta;
        v[2] += tz * delta;
    }

    pub fn hull_slide_tangent(v: &mut [f32; 3], nx: f32, nz: f32, blocked: f32, bias: f32) {
        if blocked > 0.0 {
            hull_slide(v, nx, nz, blocked, bias);
        }
    }

    pub fn pace(before: [f32; 3], p: &mut [f32; 3], cap: f32) {
        let (dx, dz) = (p[0] - before[0], p[2] - before[2]);
        let moved = (dx * dx + dz * dz).sqrt();
        if moved > cap {
            let k = cap / moved;
            p[0] = before[0] + dx * k;
            p[2] = before[2] + dz * k;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Seeded scenes.
// ---------------------------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[lo, hi)`.
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        let unit = (self.next() >> 40) as f32 / 16_777_216.0;
        lo + (hi - lo) * unit
    }

    fn chance(&mut self, one_in: u64) -> bool {
        self.next().is_multiple_of(one_in)
    }
}

struct Scene {
    terrain: TerrainSampler,
    tunnels: TunnelsState<()>,
    half: [f32; 2],
    floor_y: f32,
    ceiling_y: f32,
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

/// A vertical wall quad from `p` to `q` in plan, `y0..y1` high, as two triangles.
fn wall(tris: &mut Vec<TunnelTriangle>, p: [f32; 2], q: [f32; 2], y0: f32, y1: f32) {
    let a = [p[0], y0, p[1]];
    let b = [q[0], y0, q[1]];
    let c = [q[0], y1, q[1]];
    let d = [p[0], y1, p[1]];
    tris.push(tri(a, b, c, TunnelFaceKind::Wall));
    tris.push(tri(a, c, d, TunnelFaceKind::Wall));
}

/// A level floor quad over `[x0, x1] x [z0, z1]` at `y`, as two triangles.
fn floor_quad(tris: &mut Vec<TunnelTriangle>, x0: f32, x1: f32, z0: f32, z1: f32, y: f32) {
    tris.push(tri([x0, y, z0], [x1, y, z0], [x1, y, z1], TunnelFaceKind::Floor));
    tris.push(tri([x0, y, z0], [x1, y, z1], [x0, y, z1], TunnelFaceKind::Floor));
}

fn scene(rng: &mut Rng) -> Scene {
    let side = 8;
    let raw = (rng.range(-2.0, 2.0) / HEIGHT_METERS_PER_COUNT) as i32;
    let heights = vec![raw.clamp(0, i32::from(u16::MAX)) as u16; side * side];
    let terrain = TerrainSampler::new(HeightGrid::square(side, heights).expect("grid"), 120.0);
    let half = [rng.range(6.0, 14.0), rng.range(6.0, 14.0)];
    let floor_y = rng.range(-14.0, -8.0);
    let ceiling_y = floor_y + rng.range(3.0, 9.0);
    let mut tris = synthetic_gallery(half[0], half[1], floor_y, ceiling_y, rng.chance(2)).triangles;
    // A thin inner wall across part of the passage.
    let zc = rng.range(-half[1] * 0.5, half[1] * 0.5);
    let x0 = rng.range(-half[0], 0.0);
    let x1 = rng.range(0.0, half[0]);
    wall(&mut tris, [x0, zc], [x1, zc], floor_y, ceiling_y);
    // A raised floor with risers: a ledge, or a step a hull climbs.
    let rise = rng.range(0.2, 4.0);
    let (min_x, min_z) = (rng.range(-half[0], 0.0), rng.range(-half[1], 0.0));
    let (max_x, max_z) = (min_x + rng.range(2.0, half[0]), min_z + rng.range(2.0, half[1]));
    let top = floor_y + rise;
    floor_quad(&mut tris, min_x, max_x, min_z, max_z, top);
    wall(&mut tris, [min_x, min_z], [max_x, min_z], floor_y, top);
    wall(&mut tris, [max_x, min_z], [max_x, max_z], floor_y, top);
    wall(&mut tris, [max_x, max_z], [min_x, max_z], floor_y, top);
    wall(&mut tris, [min_x, max_z], [min_x, min_z], floor_y, top);
    Scene {
        terrain,
        tunnels: TunnelsState::<()>::with_mesh(true, TunnelCollisionMesh::new(tris)),
        half,
        floor_y,
        ceiling_y,
    }
}

fn body(rng: &mut Rng, w: &Scene) -> ([f32; 3], WallPushBody) {
    let start = [
        rng.range(-1.3 * w.half[0], 1.3 * w.half[0]),
        rng.range(w.floor_y - 1.0, w.ceiling_y + 3.0),
        rng.range(-1.3 * w.half[1], 1.3 * w.half[1]),
    ];
    // Mostly a tick of travel; one move in eight is a long jump (a fast body).
    let reach = if rng.chance(8) { 12.0 } else { 1.5 };
    let position = [
        start[0] + rng.range(-reach, reach),
        start[1] + rng.range(-1.0, 1.0),
        start[2] + rng.range(-reach, reach),
    ];
    let b = WallPushBody {
        position,
        velocity: [
            rng.range(-30.0, 30.0),
            rng.range(-10.0, 10.0),
            rng.range(-30.0, 30.0),
        ],
        altitude: rng.range(0.0, 4.0),
        prev_terrain: None,
    };
    (start, b)
}

fn assert_same(step: usize, what: &str, got: &WallPushBody, want: &WallPushBody) {
    let bits = |b: &WallPushBody| {
        (
            b.position.map(f32::to_bits),
            b.velocity.map(f32::to_bits),
            b.altitude.to_bits(),
            b.prev_terrain.map(f32::to_bits),
        )
    };
    assert_eq!(
        bits(got),
        bits(want),
        "{what} step {step}: got {got:?}, want {want:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// The contract.
// ---------------------------------------------------------------------------------------------

#[test]
fn wall_push_matches_oracle() {
    let params = DiscWallPushParams::compat_fixture();
    let mut rng = Rng(0x00C1_1A11_5EED);
    let per_scene = STEPS / SCENES;
    let mut moved = 0usize;
    let mut held = 0usize;
    let mut digest = Fnv::new();
    for s in 0..SCENES {
        let w = scene(&mut rng);
        let ground = CompatSlideGround::new(Some(&w.terrain), &w.tunnels, &NoGroundDelta);
        for i in 0..per_scene {
            let step = s * per_scene + i;
            let radius = if rng.chance(6) {
                rng.range(11.0, 34.0)
            } else {
                rng.range(0.2, 9.0)
            };
            let mover = DiscWallPush::new(
                DiscWallPushParams {
                    radius_m: radius,
                    ..params
                },
                Some(&w.terrain),
                &w.tunnels,
            );
            let (start, b) = body(&mut rng, &w);
            let last = if rng.chance(10) { None } else { Some(start) };
            let crest = if rng.chance(3) {
                Some(rng.range(0.5, 3.5))
            } else {
                None
            };
            let mut want = b;
            let want_floor = oracle::hull_step(&w, &mut want, last, crest, radius);
            let mut got = b;
            let got_floor = mover.step_hull(&ground, &mut got, last, crest);
            assert_same(step, "hull step", &got, &want);
            assert_eq!(got_floor.to_bits(), want_floor.to_bits(), "floor step {step}");
            digest.body(&got, got_floor);
            if got.position != b.position {
                moved += 1;
            }
            if radius > 11.0 && got.velocity[0] == 0.0 && got.velocity[2] == 0.0 {
                held += 1;
            }
        }
    }
    // The scenes must reach the rules, or the comparison proves little.
    assert!(moved > STEPS / 2, "only {moved} steps moved a body");
    assert!(held > 100, "only {held} wide hulls were held");
    // The oracle runs on the same target as the mover, so a rounding change both share would pass the
    // comparison; the pinned word holds every target to the same bits.
    assert_eq!(
        digest.0, WALL_PUSH_GOLDEN,
        "wall push golden moved: {:#018x}",
        digest.0
    );
}

/// FNV-1a 64 over every mover output bit of `wall_push_matches_oracle`, in step order.
const WALL_PUSH_GOLDEN: u64 = 0xdfb0_c2ac_42e4_a36e;

/// FNV-1a 64 over `u32` words.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn word(&mut self, w: u32) {
        for byte in w.to_le_bytes() {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn body(&mut self, b: &WallPushBody, floor: f32) {
        for v in b.position.iter().chain(&b.velocity) {
            self.word(v.to_bits());
        }
        self.word(b.altitude.to_bits());
        self.word(b.prev_terrain.map_or(u32::MAX, f32::to_bits));
        self.word(floor.to_bits());
    }
}

#[test]
fn wall_push_ground_pass_matches_oracle() {
    let params = GroundPassParams::compat_fixture();
    let ledge = DiscWallPushParams::compat_fixture().ledge;
    let mut rng = Rng(0x00C1_1B0D_5EED);
    for step in 0..STEPS {
        let floor_y = rng.range(-6.0, 6.0);
        let b = WallPushBody {
            position: [
                rng.range(-50.0, 50.0),
                floor_y + rng.range(-3.0, 6.0),
                rng.range(-50.0, 50.0),
            ],
            velocity: [
                rng.range(-30.0, 30.0),
                rng.range(-10.0, 10.0),
                rng.range(-30.0, 30.0),
            ],
            altitude: rng.range(0.0, 6.0),
            prev_terrain: None,
        };
        let g = KinematicGround {
            floor_y: floor_y + rng.range(-3.0, 3.0),
            armed: rng.chance(2),
            hover_driven: rng.chance(2),
            on_foot: rng.chance(3),
            jet_air: rng.chance(4),
            bleeds: rng.chance(2),
            rest_altitude_m: rng.range(0.5, 3.0),
        };
        let mut want = b;
        oracle::kinematic(&mut want, &g);
        let mut got = b;
        ground_pass(&params, &ledge, &mut got, &g);
        assert_same(step, "ground pass", &got, &want);
        let rest = rng.range(0.5, 3.0);
        oracle::crest(&mut want, g.floor_y, rest);
        crest_clamp(&params, &mut got, g.floor_y, rest);
        assert_same(step, "crest clamp", &got, &want);
    }
}

#[test]
fn wall_push_hull_slide_and_pace_match_oracle() {
    let wall = DiscWallPushParams::compat_fixture().wall;
    let mut rng = Rng(0x00C1_1C5A_5EED);
    for step in 0..STEPS {
        let angle = rng.range(-3.2, 3.2);
        let (nx, nz) = (libm::cosf(angle), libm::sinf(angle));
        let v0 = [
            rng.range(-40.0, 40.0),
            rng.range(-5.0, 5.0),
            rng.range(-40.0, 40.0),
        ];
        let v0 = if rng.chance(5) {
            [v0[0] * 1e-3, v0[1], v0[2] * 1e-3]
        } else {
            v0
        };
        let blocked = rng.range(-20.0, 20.0);
        let bias = if rng.chance(2) { 1.0 } else { -1.0 };
        let (mut want, mut got) = (v0, v0);
        oracle::hull_slide(&mut want, nx, nz, blocked, bias);
        hull_slide(&mut got, nx, nz, blocked, wall.slide_keep, bias);
        assert_eq!(
            got.map(f32::to_bits),
            want.map(f32::to_bits),
            "hull slide step {step}"
        );
        let (mut want, mut got) = (v0, v0);
        oracle::hull_slide_tangent(&mut want, nx, nz, blocked, bias);
        hull_slide_tangent(&mut got, nx, nz, blocked, wall.slide_keep, bias);
        assert_eq!(
            got.map(f32::to_bits),
            want.map(f32::to_bits),
            "tangent step {step}"
        );

        let before = [
            rng.range(-50.0, 50.0),
            rng.range(-5.0, 5.0),
            rng.range(-50.0, 50.0),
        ];
        let p0 = [
            before[0] + rng.range(-3.0, 3.0),
            before[1] + rng.range(-1.0, 1.0),
            before[2] + rng.range(-3.0, 3.0),
        ];
        let cap = rng.range(0.01, 2.0);
        let (mut want, mut got) = (p0, p0);
        oracle::pace(before, &mut want, cap);
        pace_clamp(before, &mut got, cap);
        assert_eq!(got.map(f32::to_bits), want.map(f32::to_bits), "pace step {step}");

        let radius = rng.range(0.01, 40.0);
        let passage = DiscWallPushParams::compat_fixture().passage;
        assert_eq!(
            fits_passage(radius, passage),
            oracle::hull_fits(radius),
            "fit step {step}"
        );
    }
}

/// The trait route: a [`SlideBody`] through [`SlideMover::slide`] is the hull step with the start as
/// the last position, the ridden floor read under the start, and the velocity's `y` as the spring
/// speed.
#[test]
fn wall_push_slide_is_the_hull_step() {
    let params = DiscWallPushParams::compat_fixture();
    let mut rng = Rng(0x00C1_1D51_5EED);
    for s in 0..SCENES {
        let w = scene(&mut rng);
        let ground = CompatSlideGround::new(Some(&w.terrain), &w.tunnels, &NoGroundDelta);
        for i in 0..250 {
            let radius = rng.range(0.2, 9.0);
            let mut mover = DiscWallPush::new(
                DiscWallPushParams {
                    radius_m: radius,
                    ..params
                },
                Some(&w.terrain),
                &w.tunnels,
            );
            let (start, b) = body(&mut rng, &w);
            let start_floor = sample_move_floor(
                Some(&w.terrain),
                &w.tunnels,
                &NoGroundDelta,
                start[0],
                start[2],
                start[1],
            );
            let mut want = WallPushBody {
                altitude: b.position[1] - start_floor,
                ..b
            };
            oracle::hull_step(&w, &mut want, Some(start), None, radius);
            let mut slide = SlideBody {
                start: v3(start),
                position: v3(b.position),
                velocity: v3(b.velocity),
                rest: None,
                speed_cap: f32::MAX,
            };
            mover.slide(&ground, &mut slide);
            assert_eq!(
                (
                    slide.position.to_array().map(f32::to_bits),
                    slide.velocity.to_array().map(f32::to_bits)
                ),
                (want.position.map(f32::to_bits), want.velocity.map(f32::to_bits)),
                "slide scene {s} step {i}"
            );
        }
    }
}

/// The bounds clamp runs last, after the wall push, and only when set: with the default (no
/// bounds, no ceiling) the compat bits above hold; with a box the end and the velocity across it
/// are clipped.
#[test]
fn wall_push_bounds_apply_last() {
    let w = Scene {
        terrain: TerrainSampler::new(HeightGrid::square(8, vec![0; 64]).expect("grid"), 120.0),
        tunnels: TunnelsState::<()>::with_mesh(true, synthetic_gallery(10.0, 10.0, -12.0, -6.0, false)),
        half: [10.0, 10.0],
        floor_y: -12.0,
        ceiling_y: -6.0,
    };
    let ground = CompatSlideGround::new(Some(&w.terrain), &w.tunnels, &NoGroundDelta);
    let base = DiscWallPushParams {
        radius_m: 1.0,
        ..DiscWallPushParams::compat_fixture()
    };
    assert_eq!(base.limits, MoveLimits::NONE);
    let bounded = DiscWallPushParams {
        limits: MoveLimits {
            ceiling: None,
            bounds: BoundsRule::ClampXZ {
                min: [-4.0, -4.0],
                max: [4.0, 4.0],
            },
        },
        ..base
    };
    // A body pushed off the +X wall to x = 9 stays at 9 unbounded and is clamped to 4 bounded.
    let start = [3.0, -11.0, 0.0];
    let b = WallPushBody {
        position: [9.6, -11.0, 0.0],
        velocity: [6.0, 0.0, 1.0],
        altitude: 1.0,
        prev_terrain: None,
    };
    let mut free = b;
    DiscWallPush::new(base, Some(&w.terrain), &w.tunnels).step_hull(&ground, &mut free, Some(start), None);
    assert!((free.position[0] - 9.0).abs() < 1e-4, "{free:?}");
    let mut held = b;
    DiscWallPush::new(bounded, Some(&w.terrain), &w.tunnels).step_hull(&ground, &mut held, Some(start), None);
    assert_eq!(held.position[0], 4.0, "{held:?}");
    assert_eq!(held.velocity[0], 0.0, "the speed across the bound is removed");
    assert_eq!(held.velocity[2], 1.0, "the speed along the bound is kept");

    // The order: a box whose lower edge is inside the wall's reach. Run last, the bound puts the end
    // the wall pushed to x = 9 back to its edge at 9.2; run before the push, the end at 9.6 would be
    // inside the box and the push would leave it at 9.
    let edge = DiscWallPushParams {
        limits: MoveLimits {
            ceiling: None,
            bounds: BoundsRule::ClampXZ {
                min: [9.2, -4.0],
                max: [9.8, 4.0],
            },
        },
        ..base
    };
    let start = [9.4, -11.0, 0.0];
    let mut free = b;
    DiscWallPush::new(base, Some(&w.terrain), &w.tunnels).step_hull(&ground, &mut free, Some(start), None);
    assert!((free.position[0] - 9.0).abs() < 1e-4, "{free:?}");
    let mut held = b;
    DiscWallPush::new(edge, Some(&w.terrain), &w.tunnels).step_hull(&ground, &mut held, Some(start), None);
    assert_eq!(
        held.position[0], 9.2,
        "the bound applies after the wall push: {held:?}"
    );
    assert_eq!(
        held.velocity[0], 6.0,
        "the speed back into the box is kept: {held:?}"
    );
}
