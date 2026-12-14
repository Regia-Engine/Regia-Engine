// SPDX-License-Identifier: MPL-2.0
//! The passage-mouth hold and the hull-box push-out of the compat layer.
//!
//! - [`hull_fits_passage`] and [`passage_hold_xz`]: a hull wider than the widest passage is held at
//!   its last plan position over a tunnel floor; a hull that fits, or one on open ground, is not.
//! - [`TunnelsState::confine_passage`]: the too-wide hull is left unconfined (not clamped to a 6 m disc
//!   and pushed into the rock); a hull that fits is confined bit for bit as [`TunnelsState::confine`].
//! - [`ground_hover_hull_held`]: the hold inside the ground step, on a synthetic buried gallery.
//! - [`push_out_of_hull_box`]: a walker capsule stops off a hull's box faces and corners.
//! - The input contract of all of them (ADR-14351): a size or box outside it never fits and never
//!   pushes, and no NaN or infinity comes out.
//! - The old routes ([`TunnelsState::confine`], [`ground_hover_hull`]) run their own code: no
//!   `Option` of the new rules stands in them (a source pin), and their output is pinned by
//!   `tests/mesh_bits.rs` and by the seeded comparisons here.
//!
//! Each new function also runs beside a reference copy of the arithmetic it implements, written
//! with the plain `f32` methods, on 100 000 seeded inputs, and the two must agree bit for bit (any
//! NaN equals any NaN; nothing else is folded). The push-out has a second, geometric oracle that
//! shares no code with it: the distance from the result to the box, in `f64`.

#![allow(clippy::unwrap_used)]
#![allow(
    clippy::disallowed_methods,
    reason = "the reference copies and the f64 oracle use the plain float methods on purpose: the compat code must match the copies bit for bit, and the oracle must not share the code it checks"
)]

use regia_world_geom::compat::hover_ground::{
    GroundDelta, HoverGroundBody, NoGroundDelta, PassageHold, TiltParams, ground_hover_hull,
    ground_hover_hull_held, ground_tilt_under, sample_move_floor,
};
use regia_world_geom::compat::mesh::synthetic_gallery;
use regia_world_geom::compat::onfoot::{
    PILOT_SKIN_M, local_to_world, push_out_of_hull_box, validate_hull_box, world_to_local,
};
use regia_world_geom::compat::sampler::{FloorSurface, TerrainSampler};
use regia_world_geom::compat::state::{
    HullSizeErrorKind, TunnelsState, hull_fits_passage, passage_hold_xz, tunnels_arm_active,
    validate_hull_size,
};

/// The widest passage of the fixture maps, metres (fixture value: a host passes its own).
const PASSAGE_MAX_M: f32 = 22.0;
/// A hull far wider than any passage (fixture value, a 66 m disc).
const HUGE_HULL_RADIUS_M: f32 = 33.0;
/// A wide hull that is still wider than the passage (fixture value, a 51 m disc).
const WIDE_HULL_RADIUS_M: f32 = 25.5;
/// A hull 7.8 m across (fixture value): it fits.
const FITTING_HULL_RADIUS_M: f32 = 3.9;

/// A cushion-tilt tuning (fixture values).
const TILT: TiltParams = TiltParams {
    span_m: 3.0,
    max: 0.61,
    ledge_m: 2.5,
};

/// A buried gallery 20 m by 20 m: floor 12 m down, lid 6 m down, open ground at 0 around it.
fn gallery() -> TunnelsState<()> {
    TunnelsState::<()>::with_mesh(true, synthetic_gallery(10.0, 10.0, -12.0, -6.0, false))
}

/// SplitMix64: a seeded stream of 64-bit words.
struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `[lo, hi)`.
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        let unit = (self.next() >> 40) as f32 / (1u64 << 24) as f32;
        lo + (hi - lo) * unit
    }

    /// Any 32-bit pattern: finite, subnormal, zero of either sign, infinite or NaN.
    fn any_bits(&mut self) -> f32 {
        f32::from_bits(self.next() as u32)
    }

    fn chance(&mut self, per_100: u64) -> bool {
        self.next() % 100 < per_100
    }
}

fn same(a: f32, b: f32) -> bool {
    a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
}

fn same2(a: Option<[f32; 2]>, b: Option<[f32; 2]>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => same(a[0], b[0]) && same(a[1], b[1]),
        _ => false,
    }
}

fn same3(a: Option<[f32; 3]>, b: Option<[f32; 3]>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.iter().zip(b).all(|(x, y)| same(*x, y)),
        _ => false,
    }
}

// --- Reference copies (plain f32 methods, the arithmetic the compat functions implement) ---------

/// The size contract in plain words: radius finite and positive, passage finite and non-negative.
fn reference_size_ok(radius: f32, passage_max_m: f32) -> bool {
    radius.is_finite() && radius > 0.0 && passage_max_m.is_finite() && passage_max_m >= 0.0
}

fn reference_fits(radius: f32) -> bool {
    reference_size_ok(radius, PASSAGE_MAX_M) && radius * 2.0 <= PASSAGE_MAX_M
}

fn reference_hold(
    radius: f32,
    on_tunnel_floor: bool,
    pos_xz: [f32; 2],
    last_xz: Option<[f32; 2]>,
) -> Option<[f32; 2]> {
    if reference_fits(radius) || !on_tunnel_floor {
        return None;
    }
    Some(last_xz.unwrap_or(pos_xz))
}

/// The box contract in plain words: everything finite, half extents non-negative, radius positive.
fn reference_box_ok(feet_xz: [f32; 2], center: [f32; 3], yaw: f32, half: [f32; 2], radius: f32) -> bool {
    feet_xz.iter().chain(center.iter()).all(|v| v.is_finite())
        && yaw.is_finite()
        && half.iter().all(|h| h.is_finite() && *h >= 0.0)
        && radius.is_finite()
        && radius > 0.0
}

/// The feet of a refused push: as they are, a non-finite component replaced by the centre's, then
/// by zero.
fn reference_refused(feet_xz: [f32; 2], center: [f32; 3]) -> [f32; 2] {
    let or = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
    [
        or(feet_xz[0], or(center[0], 0.0)),
        or(feet_xz[1], or(center[2], 0.0)),
    ]
}

fn reference_push_out_of_hull_box(
    feet_xz: [f32; 2],
    center: [f32; 3],
    yaw: f32,
    half: [f32; 2],
    radius: f32,
) -> [f32; 2] {
    if !reference_box_ok(feet_xz, center, yaw, half, radius) {
        return reference_refused(feet_xz, center);
    }
    let local = world_to_local(feet_xz[0], feet_xz[1], center, yaw);
    let clamped = [
        local[0].clamp(-half[0], half[0]),
        local[1].clamp(-half[1], half[1]),
    ];
    let (dx, dz) = (local[0] - clamped[0], local[1] - clamped[1]);
    let reach = radius + PILOT_SKIN_M;
    let dist_squared = dx * dx + dz * dz;
    let dist = dist_squared.sqrt();
    let out = if dist > 0.0 {
        if dist_squared < f32::MIN_POSITIVE {
            // Preserve the refusal when direct normalization leaves the f32 range.
            if !(reach / dist).is_finite() {
                return feet_xz;
            }
            let max_offset = dx.abs().max(dz.abs());
            let unit_dx = dx / max_offset;
            let unit_dz = dz / max_offset;
            let unit_dist = (unit_dx * unit_dx + unit_dz * unit_dz).sqrt();
            if max_offset * unit_dist >= radius {
                return feet_xz;
            }
            let scale = reach / unit_dist;
            [clamped[0] + unit_dx * scale, clamped[1] + unit_dz * scale]
        } else {
            if dist >= radius {
                return feet_xz;
            }
            let scale = reach / dist;
            [clamped[0] + dx * scale, clamped[1] + dz * scale]
        }
    } else {
        let to_x = half[0] - local[0].abs();
        let to_z = half[1] - local[1].abs();
        if to_x <= to_z {
            [
                (half[0] + reach).copysign(if local[0] == 0.0 { 1.0 } else { local[0] }),
                local[1],
            ]
        } else {
            [
                local[0],
                (half[1] + reach).copysign(if local[1] == 0.0 { 1.0 } else { local[1] }),
            ]
        }
    };
    let world = local_to_world(out[0], out[1], center, yaw);
    if world[0].is_finite() && world[1].is_finite() {
        world
    } else {
        feet_xz
    }
}

/// The distance in the hull's own frame between a point and the box, in `f64` so the oracle shares
/// no rounding with the `f32` push.
fn distance_to_box(point_xz: [f64; 2], center: [f64; 3], yaw: f64, half: [f64; 2]) -> f64 {
    let (s, c) = yaw.sin_cos();
    let dx = point_xz[0] - center[0];
    let dz = point_xz[1] - center[2];
    let local = [dx * c - dz * s, dx * s + dz * c];
    let closest = [
        local[0].clamp(-half[0], half[0]),
        local[1].clamp(-half[1], half[1]),
    ];
    let (ex, ez) = (local[0] - closest[0], local[1] - closest[1]);
    (ex * ex + ez * ez).sqrt()
}

/// A hover hull as plain fields: what the reference ground step writes directly.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Hull {
    on_foot: bool,
    position: [f32; 3],
    altitude: f32,
    velocity: [f32; 3],
    vertical_vel: f32,
    prev_terrain: Option<f32>,
    yaw: f32,
    pitch: f32,
    roll: f32,
}

impl HoverGroundBody for Hull {
    fn on_foot(&self) -> bool {
        self.on_foot
    }
    fn position(&self) -> [f32; 3] {
        self.position
    }
    fn set_position(&mut self, p: [f32; 3]) {
        self.position = p;
    }
    fn altitude(&self) -> f32 {
        self.altitude
    }
    fn set_altitude(&mut self, a: f32) {
        self.altitude = a;
    }
    fn stop_horizontal(&mut self) {
        self.velocity[0] = 0.0;
        self.velocity[2] = 0.0;
    }
    fn vertical_vel(&self) -> f32 {
        self.vertical_vel
    }
    fn set_vertical_vel(&mut self, v: f32) {
        self.vertical_vel = v;
    }
    fn set_prev_terrain(&mut self, y: Option<f32>) {
        self.prev_terrain = y;
    }
    fn yaw(&self) -> f32 {
        self.yaw
    }
    fn set_ground_tilt(&mut self, pitch: f32, roll: f32) {
        self.pitch = pitch;
        self.roll = roll;
    }
}

impl Hull {
    fn new(position: [f32; 3], altitude: f32) -> Self {
        Self {
            on_foot: false,
            position,
            altitude,
            velocity: [4.0, -0.5, 3.0],
            vertical_vel: -1.5,
            prev_terrain: None,
            yaw: 0.3,
            pitch: 9.0,
            roll: 9.0,
        }
    }

    fn same_bits(&self, other: &Hull) -> bool {
        self.on_foot == other.on_foot
            && self.position.iter().zip(other.position).all(|(a, b)| same(*a, b))
            && same(self.altitude, other.altitude)
            && self.velocity.iter().zip(other.velocity).all(|(a, b)| same(*a, b))
            && same(self.vertical_vel, other.vertical_vel)
            && match (self.prev_terrain, other.prev_terrain) {
                (None, None) => true,
                (Some(a), Some(b)) => same(a, b),
                _ => false,
            }
            && same(self.yaw, other.yaw)
            && same(self.pitch, other.pitch)
            && same(self.roll, other.roll)
    }
}

/// The ground step with the passage-mouth hold, written over the plain fields with the plain f32
/// methods: the wall rule, the hold, the ledge rule, the tilt.
fn reference_ground_hover_hull(
    entity: &mut Hull,
    radius: f32,
    last_pos: Option<[f32; 3]>,
    terrain: Option<&TerrainSampler>,
    tunnels: &TunnelsState<()>,
    ruins: &impl GroundDelta,
) -> f32 {
    let on_foot = entity.on_foot;
    let hint_y = entity.position[1];
    let altitude = entity.altitude;
    let prev_floor = hint_y - altitude;
    let mut floor_y = sample_move_floor(
        terrain,
        tunnels,
        ruins,
        entity.position[0],
        entity.position[2],
        hint_y,
    );
    if !on_foot
        && floor_y - hint_y > 2.5
        && let Some(last) = last_pos
    {
        floor_y = sample_move_floor(terrain, tunnels, ruins, last[0], last[2], hint_y);
        entity.position[0] = last[0];
        entity.position[2] = last[2];
        entity.velocity[0] = 0.0;
        entity.velocity[2] = 0.0;
    }
    if !on_foot && tunnels_arm_active(tunnels.enabled, tunnels.mesh.as_ref()) {
        let pos = entity.position;
        let on_tunnel =
            tunnels.move_floor(terrain, pos[0], pos[2], hint_y).surface == FloorSurface::TunnelFloor;
        let last_xz = last_pos.map(|p| [p[0], p[2]]);
        if let Some(hold) = reference_hold(radius, on_tunnel, [pos[0], pos[2]], last_xz) {
            entity.position[0] = hold[0];
            entity.position[2] = hold[1];
            entity.velocity[0] = 0.0;
            entity.velocity[2] = 0.0;
            floor_y = sample_move_floor(terrain, tunnels, ruins, hold[0], hold[1], hint_y);
        }
    }
    if (floor_y - prev_floor).abs() > 0.75 {
        let lifted = (hint_y - floor_y).max(0.0);
        entity.altitude = lifted;
        entity.prev_terrain = Some(floor_y);
        if lifted == 0.0 {
            entity.vertical_vel = entity.vertical_vel.max(0.0);
        }
        entity.position[1] = floor_y + lifted;
    } else {
        entity.position[1] = floor_y + entity.altitude;
    }
    if !on_foot {
        let (pitch, roll) = ground_tilt_under(&*entity, floor_y, terrain, tunnels, ruins, &TILT);
        entity.pitch = pitch;
        entity.roll = roll;
    }
    floor_y
}

// --- hull_fits_passage / passage_hold_xz ----------------------------------------------------------

#[test]
fn hull_fits_passage_refuses_hulls_wider_than_the_passage() {
    assert!(hull_fits_passage(FITTING_HULL_RADIUS_M, PASSAGE_MAX_M));
    assert!(
        hull_fits_passage(PASSAGE_MAX_M / 2.0, PASSAGE_MAX_M),
        "a hull exactly as wide fits"
    );
    assert!(!hull_fits_passage(PASSAGE_MAX_M / 2.0 + 0.01, PASSAGE_MAX_M));
    assert!(!hull_fits_passage(HUGE_HULL_RADIUS_M, PASSAGE_MAX_M));
    assert!(!hull_fits_passage(WIDE_HULL_RADIUS_M, PASSAGE_MAX_M));
    assert!(
        !hull_fits_passage(f32::NAN, PASSAGE_MAX_M),
        "a NaN radius never fits"
    );
    assert!(!hull_fits_passage(f32::INFINITY, PASSAGE_MAX_M));
    // The passage size is the caller's: a wider passage takes the wide hull.
    assert!(hull_fits_passage(WIDE_HULL_RADIUS_M, 60.0));
}

#[test]
fn passage_hold_keeps_the_last_plan_position_and_never_pulls_a_first_tick_in() {
    let inside = [1.0, -2.0];
    let outside = [80.0, -2.0];
    for radius in [HUGE_HULL_RADIUS_M, WIDE_HULL_RADIUS_M] {
        assert_eq!(
            passage_hold_xz(radius, PASSAGE_MAX_M, true, inside, Some(outside)),
            Some(outside),
            "back to the last plan position"
        );
        assert_eq!(
            passage_hold_xz(radius, PASSAGE_MAX_M, true, inside, None),
            Some(inside),
            "a first tick is held where it is"
        );
        assert_eq!(
            passage_hold_xz(radius, PASSAGE_MAX_M, false, inside, Some(outside)),
            None,
            "open ground: no hold"
        );
    }
    assert_eq!(
        passage_hold_xz(FITTING_HULL_RADIUS_M, PASSAGE_MAX_M, true, inside, Some(outside)),
        None,
        "a hull that fits is not held"
    );
}

#[test]
fn passage_hold_matches_the_reference_on_seeded_inputs() {
    let mut rng = Seeded(0x5eed_0001);
    for _ in 0..100_000 {
        let radius = if rng.chance(50) {
            rng.any_bits()
        } else {
            rng.range(0.0, 40.0)
        };
        let on = rng.chance(50);
        let pos = [rng.any_bits(), rng.any_bits()];
        let last = rng.chance(80).then(|| [rng.any_bits(), rng.any_bits()]);
        assert_eq!(
            hull_fits_passage(radius, PASSAGE_MAX_M),
            reference_fits(radius),
            "{radius:?}"
        );
        assert!(
            same2(
                passage_hold_xz(radius, PASSAGE_MAX_M, on, pos, last),
                reference_hold(radius, on, pos, last)
            ),
            "{radius:?} {on} {pos:?} {last:?}"
        );
    }
}

// --- confine_passage -------------------------------------------------------------------------------

#[test]
fn confine_passage_leaves_a_too_wide_hull_unconfined_and_confines_one_that_fits() {
    let tunnels = gallery();
    let inside = [1.0, -11.0, 2.0];
    let floor = tunnels.move_floor(None, inside[0], inside[2], inside[1]);
    assert_eq!(
        floor.surface,
        FloorSurface::TunnelFloor,
        "the body is in the gallery: {floor:?}"
    );
    let floor_y = floor.point[1];
    for radius in [HUGE_HULL_RADIUS_M, WIDE_HULL_RADIUS_M] {
        assert!(
            tunnels.confine(None, inside, floor_y, radius).is_some(),
            "the plain confine clamps the disc and pushes it"
        );
        assert_eq!(
            tunnels.confine_passage(None, inside, floor_y, radius, PASSAGE_MAX_M),
            None,
            "a hull wider than the passage is not pushed into the rock"
        );
    }
    let fits = tunnels.confine_passage(None, inside, floor_y, FITTING_HULL_RADIUS_M, PASSAGE_MAX_M);
    assert!(fits.is_some(), "a hull that fits still meets the walls");
    assert!(same3(
        fits,
        tunnels.confine(None, inside, floor_y, FITTING_HULL_RADIUS_M)
    ));
    // Open ground and the tunnels off: no confinement either way.
    assert_eq!(
        tunnels.confine_passage(None, [40.0, 1.0, 0.0], 0.0, FITTING_HULL_RADIUS_M, PASSAGE_MAX_M),
        None
    );
    assert_eq!(
        TunnelsState::<()>::disabled().confine_passage(None, inside, floor_y, 3.0, PASSAGE_MAX_M),
        None
    );
}

#[test]
fn confine_passage_matches_the_reference_on_seeded_inputs() {
    let tunnels = gallery();
    let off = TunnelsState::<()>::disabled();
    let mut rng = Seeded(0x5eed_0002);
    for i in 0..100_000 {
        let state = if i % 10 == 0 { &off } else { &tunnels };
        let pos = [
            rng.range(-14.0, 14.0),
            rng.range(-13.0, 2.0),
            rng.range(-14.0, 14.0),
        ];
        let floor_y = if pos[1] < -5.0 { -12.0 } else { 0.0 };
        let radius = if rng.chance(5) {
            rng.any_bits()
        } else {
            rng.range(0.0, 40.0)
        };
        let reference = if reference_fits(radius) {
            state.confine(None, pos, floor_y, radius)
        } else {
            // A hull too wide for the passage, or a size outside the contract: `None`, whatever
            // the floor under it is.
            None
        };
        assert!(
            same3(
                state.confine_passage(None, pos, floor_y, radius, PASSAGE_MAX_M),
                reference
            ),
            "{pos:?} {radius:?}"
        );
    }
}

// --- ground_hover_hull_held ------------------------------------------------------------------------

#[test]
fn passage_hold_stops_a_too_wide_hull_at_the_mouth() {
    let tunnels = gallery();
    let hold = PassageHold {
        radius_m: HUGE_HULL_RADIUS_M,
        passage_max_m: PASSAGE_MAX_M,
    };
    // The move put the hull's centre over the gallery floor; last tick it was on open ground.
    let last = [30.0, 1.0, 0.0];
    let moved = [8.0, -11.0, 0.0];
    assert_eq!(
        tunnels.move_floor(None, moved[0], moved[2], moved[1]).surface,
        FloorSurface::TunnelFloor
    );
    let mut hull = Hull::new(moved, 1.0);
    let floor = ground_hover_hull_held(
        &mut hull,
        Some(last),
        None,
        &tunnels,
        &NoGroundDelta,
        &TILT,
        Some(hold),
    );
    assert_eq!(
        [hull.position[0], hull.position[2]],
        [last[0], last[2]],
        "held at the mouth"
    );
    assert_eq!(hull.velocity, [0.0, -0.5, 0.0], "horizontal speed dropped");
    let there = sample_move_floor(None, &tunnels, &NoGroundDelta, last[0], last[2], moved[1]);
    assert_eq!(
        floor.to_bits(),
        there.to_bits(),
        "grounded on the floor at the held position"
    );

    // First tick (no last position): held where it is.
    let mut first = Hull::new(moved, 1.0);
    ground_hover_hull_held(
        &mut first,
        None,
        None,
        &tunnels,
        &NoGroundDelta,
        &TILT,
        Some(hold),
    );
    assert_eq!([first.position[0], first.position[2]], [moved[0], moved[2]]);
    assert_eq!(first.velocity, [0.0, -0.5, 0.0]);

    // A hull that fits goes in, exactly as the step without a hold moves it.
    let fits = PassageHold {
        radius_m: FITTING_HULL_RADIUS_M,
        ..hold
    };
    let mut a = Hull::new(moved, 1.0);
    let mut b = a;
    let fa = ground_hover_hull_held(
        &mut a,
        Some(last),
        None,
        &tunnels,
        &NoGroundDelta,
        &TILT,
        Some(fits),
    );
    let fb = ground_hover_hull(&mut b, Some(last), None, &tunnels, &NoGroundDelta, &TILT);
    assert_eq!(fa.to_bits(), fb.to_bits());
    assert!(a.same_bits(&b), "{a:?} vs {b:?}");
    assert_eq!([a.position[0], a.position[2]], [moved[0], moved[2]], "not held");

    // On foot, and with the tunnels off: no hold.
    let mut walker = Hull::new(moved, 1.0);
    walker.on_foot = true;
    ground_hover_hull_held(
        &mut walker,
        Some(last),
        None,
        &tunnels,
        &NoGroundDelta,
        &TILT,
        Some(hold),
    );
    assert_eq!([walker.position[0], walker.position[2]], [moved[0], moved[2]]);
    let off = TunnelsState::<()>::disabled();
    let mut plain = Hull::new([8.0, 1.0, 0.0], 1.0);
    ground_hover_hull_held(
        &mut plain,
        Some(last),
        None,
        &off,
        &NoGroundDelta,
        &TILT,
        Some(hold),
    );
    assert_eq!([plain.position[0], plain.position[2]], [8.0, 0.0]);

    // On open ground beside the gallery the wide hull moves freely.
    let mut beside = Hull::new([20.0, 1.0, 0.0], 1.0);
    ground_hover_hull_held(
        &mut beside,
        Some(last),
        None,
        &tunnels,
        &NoGroundDelta,
        &TILT,
        Some(hold),
    );
    assert_eq!([beside.position[0], beside.position[2]], [20.0, 0.0]);
}

#[test]
fn ground_hover_hull_without_a_hold_is_unchanged() {
    let tunnels = gallery();
    let mut rng = Seeded(0x5eed_0003);
    for _ in 0..2_000 {
        let pos = [
            rng.range(-20.0, 20.0),
            rng.range(-12.0, 3.0),
            rng.range(-20.0, 20.0),
        ];
        let last = rng.chance(80).then(|| {
            [
                rng.range(-20.0, 20.0),
                rng.range(-12.0, 3.0),
                rng.range(-20.0, 20.0),
            ]
        });
        let mut a = Hull::new(pos, rng.range(0.0, 3.0));
        a.yaw = rng.range(-3.2, 3.2);
        let mut b = a;
        let fa = ground_hover_hull(&mut a, last, None, &tunnels, &NoGroundDelta, &TILT);
        let fb = ground_hover_hull_held(&mut b, last, None, &tunnels, &NoGroundDelta, &TILT, None);
        assert_eq!(fa.to_bits(), fb.to_bits());
        assert!(a.same_bits(&b), "{a:?} vs {b:?}");
    }
}

#[test]
fn ground_hover_hull_held_matches_the_reference_on_seeded_inputs() {
    let tunnels = gallery();
    let off = TunnelsState::<()>::disabled();
    let mut rng = Seeded(0x5eed_0004);
    let mut held = 0;
    for i in 0..100_000 {
        let state = if i % 10 == 0 { &off } else { &tunnels };
        let inside = rng.chance(50);
        let ground = if inside { -12.0 } else { 0.0 };
        let altitude = rng.range(0.0, 3.0);
        let pos = [rng.range(-25.0, 25.0), ground + altitude, rng.range(-25.0, 25.0)];
        let last = rng.chance(85).then(|| {
            let y = if rng.chance(50) { -12.0 } else { 0.0 } + rng.range(0.0, 3.0);
            [rng.range(-25.0, 25.0), y, rng.range(-25.0, 25.0)]
        });
        let radius = if rng.chance(2) {
            rng.any_bits()
        } else {
            rng.range(0.3, 40.0)
        };
        let mut hull = Hull::new(pos, altitude);
        hull.on_foot = rng.chance(10);
        hull.yaw = rng.range(-3.2, 3.2);
        hull.velocity = [rng.range(-9.0, 9.0), rng.range(-3.0, 3.0), rng.range(-9.0, 9.0)];
        hull.vertical_vel = rng.range(-4.0, 4.0);
        let mut reference = hull;
        let hold = PassageHold {
            radius_m: radius,
            passage_max_m: PASSAGE_MAX_M,
        };
        let f = ground_hover_hull_held(&mut hull, last, None, state, &NoGroundDelta, &TILT, Some(hold));
        let fr = reference_ground_hover_hull(&mut reference, radius, last, None, state, &NoGroundDelta);
        assert!(same(f, fr), "floor {f} vs {fr}: {pos:?} {last:?} {radius:?}");
        assert!(hull.same_bits(&reference), "{hull:?} vs {reference:?}");
        if hull.velocity[0] == 0.0 && hull.velocity[2] == 0.0 {
            held += 1;
        }
    }
    assert!(
        held > 1_000,
        "the seeded run reaches the hold and the wall rule ({held})"
    );
}

// --- push_out_of_hull_box --------------------------------------------------------------------------

/// A hull box 66 m across and 90 m long (fixture values), facing +Z.
const BOX_HALF: [f32; 2] = [33.0, 45.0];
const CAPSULE_M: f32 = 0.5;

#[test]
fn push_out_of_hull_box_stops_a_walker_at_the_flank_not_at_a_disc_around_the_hull() {
    let center = [100.0, 0.0, -50.0];
    // Beside the flank, inside the capsule radius of the face: pushed out to radius + skin.
    let near = [center[0] + BOX_HALF[0] + 0.2, center[2] + 10.0];
    let out = push_out_of_hull_box(near, center, 0.0, BOX_HALF, CAPSULE_M);
    assert!(
        (out[0] - (center[0] + BOX_HALF[0] + CAPSULE_M + PILOT_SKIN_M)).abs() < 1e-4,
        "{out:?}"
    );
    assert!((out[1] - near[1]).abs() < 1e-4, "slides along the face: {out:?}");
    // Clear of the flank by more than the capsule: unchanged, bit for bit.
    let clear = [center[0] + BOX_HALF[0] + 2.0, center[2]];
    assert_eq!(
        push_out_of_hull_box(clear, center, 0.0, BOX_HALF, CAPSULE_M),
        clear
    );
}

#[test]
fn push_out_of_hull_box_leaves_through_the_nearest_face_and_rounds_corners() {
    let center = [0.0, 0.0, 0.0];
    // Inside, nearest to the +X face.
    let inside = [30.0, 5.0];
    let out = push_out_of_hull_box(inside, center, 0.0, BOX_HALF, CAPSULE_M);
    assert!(
        (out[0] - (BOX_HALF[0] + CAPSULE_M + PILOT_SKIN_M)).abs() < 1e-4,
        "{out:?}"
    );
    assert!((out[1] - 5.0).abs() < 1e-4);
    // Inside, nearest to the -Z face (the tail).
    let tail = [0.0, -44.0];
    let out = push_out_of_hull_box(tail, center, 0.0, BOX_HALF, CAPSULE_M);
    assert!(
        (out[1] + (BOX_HALF[1] + CAPSULE_M + PILOT_SKIN_M)).abs() < 1e-4,
        "{out:?}"
    );
    // At the centre: out through +X (the nearer face, sign +1 on the centre line).
    let out = push_out_of_hull_box([0.0, 0.0], center, 0.0, BOX_HALF, CAPSULE_M);
    assert!(out[0] > BOX_HALF[0], "{out:?}");
    // Off a corner: pushed along the diagonal to the capsule's reach.
    let corner = [BOX_HALF[0] + 0.2, BOX_HALF[1] + 0.2];
    let out = push_out_of_hull_box(corner, center, 0.0, BOX_HALF, CAPSULE_M);
    let d = ((out[0] - BOX_HALF[0]).powi(2) + (out[1] - BOX_HALF[1]).powi(2)).sqrt();
    assert!((d - (CAPSULE_M + PILOT_SKIN_M)).abs() < 1e-4, "{out:?} {d}");
    // A turned hull: the box turns with it (the push is in the hull's own frame).
    let yaw = 0.7;
    let local_side = local_to_world(BOX_HALF[0] + 0.2, 3.0, center, yaw);
    let out = push_out_of_hull_box(local_side, center, yaw, BOX_HALF, CAPSULE_M);
    let back = world_to_local(out[0], out[1], center, yaw);
    assert!(
        (back[0] - (BOX_HALF[0] + CAPSULE_M + PILOT_SKIN_M)).abs() < 1e-3,
        "{back:?}"
    );
}

#[test]
fn push_out_of_hull_box_matches_the_reference_on_seeded_inputs() {
    let mut rng = Seeded(0x5eed_0005);
    for _ in 0..100_000 {
        let center = [
            rng.range(-50.0, 50.0),
            rng.range(-5.0, 5.0),
            rng.range(-50.0, 50.0),
        ];
        let half = [
            if rng.chance(5) { 0.0 } else { rng.range(0.0, 40.0) },
            if rng.chance(5) { 0.0 } else { rng.range(0.0, 50.0) },
        ];
        let yaw = if rng.chance(10) { 0.0 } else { rng.range(-4.0, 4.0) };
        let radius = rng.range(0.0, 5.0);
        let feet = if rng.chance(5) {
            [center[0], center[2]]
        } else {
            let reach_x = half[0] + radius + 2.0;
            let reach_z = half[1] + radius + 2.0;
            let reach = reach_x.max(reach_z);
            [
                center[0] + rng.range(-reach, reach),
                center[2] + rng.range(-reach, reach),
            ]
        };
        let a = push_out_of_hull_box(feet, center, yaw, half, radius);
        let b = reference_push_out_of_hull_box(feet, center, yaw, half, radius);
        assert!(
            same(a[0], b[0]) && same(a[1], b[1]),
            "{feet:?} {center:?} {yaw} {half:?} {radius}: {a:?} vs {b:?}"
        );
    }
}

// --- The push-out at any distance: the whole stand-off, never a scaled-down one -----------------

/// 2^-22, two ulps of 1.0: a hair off the face at `1.0`, far under 1e-6 m.
const OFF_FACE: f32 = f32::EPSILON * 2.0;
/// A hull box at the origin for the clearance tests: unit half extents, capsule radius 0.5.
const UNIT_BOX: ([f32; 3], [f32; 2], f32) = ([0.0, 0.0, 0.0], [1.0, 1.0], 0.5);

/// The distance from a point to the box in `f64`, so the oracle shares no rounding with the push.
fn clearance(point: [f32; 2], center: [f32; 3], yaw: f32, half: [f32; 2]) -> f64 {
    let wide = |v: f32| v as f64;
    distance_to_box(
        [wide(point[0]), wide(point[1])],
        [wide(center[0]), wide(center[1]), wide(center[2])],
        wide(yaw),
        [wide(half[0]), wide(half[1])],
    )
}

/// Assert a pushed capsule is clear of the box: a whole stand-off (`radius + PILOT_SKIN_M`) from
/// it, so never overlapping. Returns the distance.
fn assert_stand_off(
    out: [f32; 2],
    center: [f32; 3],
    yaw: f32,
    half: [f32; 2],
    radius: f32,
    what: &str,
) -> f64 {
    assert!(
        out[0].is_finite() && out[1].is_finite(),
        "{what}: not finite: {out:?}"
    );
    let d = clearance(out, center, yaw, half);
    // The push rounds in `f32` at the magnitude of the coordinates: a few ulps of that.
    let tol = 1e-5 + 1e-7 * (center[0].abs() + center[2].abs() + half[0] + half[1] + radius) as f64;
    assert!(
        d >= radius as f64 - tol,
        "{what}: still overlapping ({d} < {radius}): {out:?}"
    );
    assert!(
        d >= (radius + PILOT_SKIN_M) as f64 - tol,
        "{what}: not a whole stand-off ({d}): {out:?}"
    );
    d
}

/// Assert a pushed capsule is past a face widened by the radius (a push off a face; a corner
/// stand-off is a rounded corner of that widened box, not past a face of it).
fn assert_past_a_face(out: [f32; 2], center: [f32; 3], yaw: f32, half: [f32; 2], radius: f32) {
    let wide = |v: f32| v as f64;
    let (s, c) = wide(yaw).sin_cos();
    let (dx, dz) = (wide(out[0] - center[0]), wide(out[1] - center[2]));
    let local = [dx * c - dz * s, dx * s + dz * c];
    assert!(
        local[0].abs() >= wide(half[0] + radius) - 1e-5 || local[1].abs() >= wide(half[1] + radius) - 1e-5,
        "inside a face widened by the radius: {out:?} (local {local:?})"
    );
}

/// A capsule a hair off a hull's face is still overlapping it. The push is the offset from the
/// face taken to the whole stand-off `radius + PILOT_SKIN_M`: with `feet = [1 + 2^-22, 0]`, the
/// unit box at the origin, yaw 0 and radius 0.5, the feet end at 1.54, clear of the face widened
/// by the radius (1.5). A 1e-6 floor under the distance would scale the push down to 0.13 m and
/// leave the capsule inside the widened face.
#[test]
fn push_out_of_hull_box_takes_a_capsule_a_hair_off_a_face_to_the_whole_stand_off() {
    let (center, half, radius) = UNIT_BOX;
    let feet = [1.0 + OFF_FACE, 0.0];
    assert_ne!(feet[0], 1.0, "the offset is representable");
    let out = push_out_of_hull_box(feet, center, 0.0, half, radius);
    assert_stand_off(out, center, 0.0, half, radius, "a hair off +X");
    assert_past_a_face(out, center, 0.0, half, radius);
    assert!(out[0] >= 1.0 + radius, "clear of the widened face: {out:?}");
    assert!((out[0] - (1.0 + radius + PILOT_SKIN_M)).abs() < 1e-6, "{out:?}");
    assert_eq!(out[1], 0.0);

    // The same hair off every other face, and at other points along the faces.
    for (feet, face) in [
        ([-1.0 - OFF_FACE, 0.0], -1.0),
        ([0.0, 1.0 + OFF_FACE], 1.0),
        ([0.0, -1.0 - OFF_FACE], -1.0),
        ([1.0 + OFF_FACE, -0.75], 1.0),
        ([-0.5, 1.0 + OFF_FACE], 1.0),
        ([-1.0 - OFF_FACE, 0.6], -1.0),
    ] {
        let out = push_out_of_hull_box(feet, center, 0.0, half, radius);
        assert_stand_off(out, center, 0.0, half, radius, "a hair off a face");
        assert_past_a_face(out, center, 0.0, half, radius);
        assert!(
            out[0].abs() >= 1.0 + radius || out[1].abs() >= 1.0 + radius,
            "{feet:?} -> {out:?}: past the face at {face}"
        );
    }

    // Whole stand-offs at ordinary distances too: one to three ulps of the face, and either side
    // of the old 1e-6 floor (8 ulps of 1.0 is 9.5e-7, 9 ulps is 1.07e-6).
    for ulps in [1, 2, 3, 8, 9, 10, 64, 8389] {
        let feet = [1.0 + f32::EPSILON * ulps as f32, 0.25];
        let out = push_out_of_hull_box(feet, center, 0.0, half, radius);
        assert_stand_off(out, center, 0.0, half, radius, "near the old floor");
        assert_past_a_face(out, center, 0.0, half, radius);
    }
}

/// Feet exactly on a face or a corner, inside the box, an offset too small to measure (its square
/// underflows to zero), and off every corner: each ends a whole stand-off from the box.
#[test]
fn push_out_of_hull_box_clears_face_corner_and_unmeasurable_points() {
    let (center, half, radius) = UNIT_BOX;
    // Exactly on the faces: out through the nearest one.
    for feet in [[1.0, 0.25], [-1.0, -0.9], [0.3, 1.0], [-0.6, -1.0]] {
        let out = push_out_of_hull_box(feet, center, 0.0, half, radius);
        assert_stand_off(out, center, 0.0, half, radius, "on a face");
        assert_past_a_face(out, center, 0.0, half, radius);
    }
    // Inside the box, nearest each face and on a centre line.
    for feet in [[0.9, 0.1], [-0.95, 0.0], [0.0, 0.98], [0.0, -0.97], [0.0, 0.0]] {
        let out = push_out_of_hull_box(feet, center, 0.0, half, radius);
        assert_stand_off(out, center, 0.0, half, radius, "inside");
        assert_past_a_face(out, center, 0.0, half, radius);
    }
    // Exactly on a corner.
    for feet in [[1.0, 1.0], [-1.0, 1.0], [1.0, -1.0], [-1.0, -1.0]] {
        let out = push_out_of_hull_box(feet, center, 0.0, half, radius);
        assert_stand_off(out, center, 0.0, half, radius, "on a corner");
        assert_past_a_face(out, center, 0.0, half, radius);
    }
    // Off every corner: along the diagonal, and a hair off it.
    for (sx, sz) in [(1.0, 1.0), (-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)] {
        for (off, what) in [(0.2, "off a corner"), (OFF_FACE, "a hair off a corner")] {
            let feet = [sx * (1.0 + off), sz * (1.0 + off)];
            let out = push_out_of_hull_box(feet, center, 0.0, half, radius);
            let d = assert_stand_off(out, center, 0.0, half, radius, what);
            let corner = [sx as f64, sz as f64];
            let d_corner = ((out[0] as f64 - corner[0]).powi(2) + (out[1] as f64 - corner[1]).powi(2)).sqrt();
            assert!(
                (d - d_corner).abs() < 1e-9 && (d - 0.54).abs() < 1e-6,
                "{feet:?} -> {out:?}"
            );
        }
    }
    // An offset too small to measure: its square underflows, so there is no direction to scale.
    // It needs a box edge at a coordinate fine enough to hold it (a flat box at the origin, a
    // box smaller than an atom): the feet leave through the nearest face instead.
    let flat = [0.0, 1.0];
    for (x, sign) in [(1e-30, 1.0), (-3e-30, -1.0)] {
        let feet = [x, 0.25];
        let local = world_to_local(feet[0], feet[1], center, 0.0);
        assert_eq!(local[0], x, "the offset is intact");
        assert_eq!(local[0] * local[0], 0.0, "the squared offset underflows");
        let out = push_out_of_hull_box(feet, center, 0.0, flat, radius);
        assert_stand_off(out, center, 0.0, flat, radius, "unmeasurable, off a flat box");
        assert_past_a_face(out, center, 0.0, flat, radius);
        assert!((out[0] - sign * (radius + PILOT_SKIN_M)).abs() < 1e-6, "{out:?}");
    }
    // The same hair beside a turned flat box: the turn's rounding leaves it on the face or a
    // rounding residue off it; either way it ends a whole stand-off out.
    for yaw in [0.7, -1.9] {
        for x in [1e-30, -3e-30] {
            let feet = local_to_world(x, 0.25, center, yaw);
            let out = push_out_of_hull_box(feet, center, yaw, flat, radius);
            assert_stand_off(
                out,
                center,
                yaw,
                flat,
                radius,
                "unmeasurable, beside a turned flat box",
            );
            assert_past_a_face(out, center, yaw, flat, radius);
        }
    }
    let tiny = [1e-30, 1e-30];
    for feet in [[2e-30, 0.0], [-2e-30, 3e-30], [0.0, -5e-30]] {
        let out = push_out_of_hull_box(feet, center, 0.0, tiny, radius);
        assert_stand_off(out, center, 0.0, tiny, radius, "unmeasurable, off a tiny box");
        assert_past_a_face(out, center, 0.0, tiny, radius);
    }
}

/// A nonzero subnormal squared distance can round upward, so its square root overestimates
/// the offset and a direct division leaves the capsule short of its stand-off.
#[test]
fn push_out_of_hull_box_clears_nonzero_subnormal_squared_offsets() {
    let center = [0.0; 3];
    let half = [0.0, 1.0];
    let radius = 0.5;
    for x in [3e-23_f32, -3e-23, 5e-23, -5e-23, 9e-23, -9e-23] {
        let squared = x * x;
        assert!(squared > 0.0 && squared < f32::MIN_POSITIVE);
        let out = push_out_of_hull_box([x, 0.25], center, 0.0, half, radius);
        assert_stand_off(out, center, 0.0, half, radius, "subnormal squared offset");
        assert_past_a_face(out, center, 0.0, half, radius);
        assert_eq!(
            push_out_of_hull_box([x, 0.25], center, 0.0, half, 1e-30),
            [x, 0.25],
            "a capsule smaller than the offset is already clear"
        );
    }
    for feet in [[3e-23, 3e-23], [-3e-23, 3e-23], [3e-23, -3e-23]] {
        let out = push_out_of_hull_box(feet, center, 0.0, [0.0; 2], radius);
        let distance = assert_stand_off(out, center, 0.0, [0.0; 2], radius, "subnormal corner");
        let reach = f64::from(radius + PILOT_SKIN_M);
        assert!((distance - reach).abs() < 1e-6);
        assert!((out[0].abs() - out[1].abs()).abs() < 1e-6);
        assert_eq!(out[0].is_sign_positive(), feet[0].is_sign_positive());
        assert_eq!(out[1].is_sign_positive(), feet[1].is_sign_positive());
    }
}

/// A turned hull: the push is taken in the hull's own frame, so a hair off a rotated face ends a
/// whole stand-off off it, on every face and at every corner.
#[test]
fn push_out_of_hull_box_clears_the_faces_and_corners_of_a_turned_hull() {
    let (_, half, radius) = UNIT_BOX;
    for yaw in [0.7, -1.9, 2.9, 3.1, -0.001] {
        let center = [40.0, -3.0, -25.0];
        let local_of = |local: [f32; 2]| local_to_world(local[0], local[1], center, yaw);
        let reach = radius + PILOT_SKIN_M;
        for (feet_local, clear_local) in [
            ([1.0 + OFF_FACE, 0.0], [1.0 + reach, 0.0]),
            ([-1.0 - OFF_FACE, 0.4], [-1.0 - reach, 0.4]),
            ([0.2, 1.0 + OFF_FACE], [0.2, 1.0 + reach]),
            ([-0.3, -1.0 - OFF_FACE], [-0.3, -1.0 - reach]),
            ([1.0, 0.4], [1.0 + reach, 0.4]),
            ([-1.0, -0.2], [-1.0 - reach, -0.2]),
        ] {
            let feet = local_of(feet_local);
            let out = push_out_of_hull_box(feet, center, yaw, half, radius);
            assert_stand_off(out, center, yaw, half, radius, "off a turned face");
            assert_past_a_face(out, center, yaw, half, radius);
            let back = world_to_local(out[0], out[1], center, yaw);
            assert!(
                (back[0] - clear_local[0]).abs() < 1e-4 && (back[1] - clear_local[1]).abs() < 1e-4,
                "yaw {yaw}: {feet:?} -> {out:?} (local {back:?})"
            );
        }
        for (sx, sz) in [(1.0, 1.0), (-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)] {
            for (off, what) in [
                (0.2, "off a turned corner"),
                (OFF_FACE, "a hair off a turned corner"),
            ] {
                let feet = local_of([sx * (1.0 + off), sz * (1.0 + off)]);
                let out = push_out_of_hull_box(feet, center, yaw, half, radius);
                assert_stand_off(out, center, yaw, half, radius, what);
            }
        }
        for (feet_local, what) in [
            ([1.0, 0.4], "on a turned face"),
            ([0.0, 0.0], "inside a turned hull"),
        ] {
            let out = push_out_of_hull_box(local_of(feet_local), center, yaw, half, radius);
            assert_stand_off(out, center, yaw, half, radius, what);
            assert_past_a_face(out, center, yaw, half, radius);
        }
        // The rotation round trip can put an authored corner just outside both faces.
        // Its full stand-off follows the rounded corner, rather than a square expansion.
        let out = push_out_of_hull_box(local_of([1.0, -1.0]), center, yaw, half, radius);
        let distance = assert_stand_off(out, center, yaw, half, radius, "on a turned corner");
        assert!((distance - f64::from(reach)).abs() < 1e-5);
        let back = world_to_local(out[0], out[1], center, yaw);
        assert!(back[0] >= half[0] - 1e-5 && back[1] <= -half[1] + 1e-5);
    }
}

/// The geometric oracle over 100 000 seeded boxes: whatever the push does, the capsule it leaves
/// is a whole stand-off from the box, or it was clear to begin with and came back unchanged. The
/// feet are placed by ulps off the faces and the corners, where a scaled-down push leaves them
/// overlapping, and at an offset too small to measure.
#[test]
fn push_out_of_hull_box_leaves_every_capsule_clear_of_the_box() {
    let mut rng = Seeded(0x5eed_0006);
    let mut pushed = 0;
    for i in 0..100_000 {
        let mut center = [
            rng.range(-50.0, 50.0),
            rng.range(-5.0, 5.0),
            rng.range(-50.0, 50.0),
        ];
        let mut half = [
            if rng.chance(5) { 0.0 } else { rng.range(0.1, 40.0) },
            if rng.chance(5) { 0.0 } else { rng.range(0.1, 50.0) },
        ];
        let mut yaw = if rng.chance(10) { 0.0 } else { rng.range(-4.0, 4.0) };
        let radius = rng.range(0.05, 5.0);
        let local = match i % 6 {
            // A hair (1 to 64 times 2^-22 m) off a face.
            0 => {
                let ulps = 1 + rng.next() % 64;
                let face = rng.range(-half[0], half[0]);
                let x = if rng.chance(50) {
                    half[0] + OFF_FACE * ulps as f32
                } else {
                    -half[0] - OFF_FACE * ulps as f32
                };
                [x, face]
            }
            // A hair off a corner, on the diagonal.
            1 => {
                let ulps = 1 + rng.next() % 64;
                let sx = if rng.chance(50) { 1.0 } else { -1.0 };
                let sz = if rng.chance(50) { 1.0 } else { -1.0 };
                [
                    sx * (half[0] + OFF_FACE * ulps as f32),
                    sz * (half[1] + OFF_FACE * ulps as f32),
                ]
            }
            // Inside.
            2 => [rng.range(-half[0], half[0]), rng.range(-half[1], half[1])],
            // Unmeasurable: off a flat box at the origin (the offset survives only there).
            3 => {
                (center, yaw, half) = ([0.0; 3], 0.0, [0.0, half[1]]);
                [1e-30, rng.range(-half[1], half[1])]
            }
            // Unmeasurable: off a box smaller than an atom, at the origin.
            4 => {
                (center, yaw, half) = ([0.0; 3], 0.0, [1e-30, 1e-30]);
                [2e-30, rng.range(-3e-30, 3e-30)]
            }
            // Around the box.
            _ => [
                rng.range(-half[0] - 6.0, half[0] + 6.0),
                rng.range(-half[1] - 6.0, half[1] + 6.0),
            ],
        };
        let feet = local_to_world(local[0], local[1], center, yaw);
        let out = push_out_of_hull_box(feet, center, yaw, half, radius);
        let say = "half {half:?} yaw {yaw} radius {radius}: {feet:?} -> {out:?}";
        assert!(out[0].is_finite() && out[1].is_finite(), "not finite: {say}");
        let same_feet = out[0].to_bits() == feet[0].to_bits() && out[1].to_bits() == feet[1].to_bits();
        let d_out = clearance(out, center, yaw, half);
        // A few ulps of the coordinates the push rounds at.
        let tol = 1e-5 + 1e-7 * (center[0].abs() + center[2].abs() + half[0] + half[1] + radius) as f64;
        if same_feet {
            assert!(
                clearance(feet, center, yaw, half) >= radius as f64 - tol,
                "unchanged while overlapping: {say}"
            );
        } else {
            pushed += 1;
            assert!(d_out >= radius as f64 - tol, "still overlapping ({d_out}): {say}");
            assert!(
                d_out >= (radius + PILOT_SKIN_M) as f64 - tol,
                "not a whole stand-off ({d_out}): {say}"
            );
        }
    }
    assert!(pushed > 50_000, "the seeded feet overlap often enough ({pushed})");
}

// --- The input contract (ADR-14351) ----------------------------------------------------------------

/// The passage rules refuse every size outside the contract: a NaN, an infinity, a zero or
/// negative radius, a negative or infinite passage. None fits, so none is dragged into a tunnel:
/// the hold holds and `confine_passage` leaves the hull unconfined. A bare diameter test would
/// let a negative radius, a negative-infinite radius and two infinities fit.
#[test]
fn passage_sizes_outside_the_contract_never_fit() {
    let inside = [1.0, -2.0];
    let outside = [80.0, -2.0];
    let bad = [
        (-1.0, PASSAGE_MAX_M),
        (f32::NEG_INFINITY, PASSAGE_MAX_M),
        (f32::INFINITY, f32::INFINITY),
        (f32::NAN, PASSAGE_MAX_M),
        (f32::INFINITY, PASSAGE_MAX_M),
        (0.0, PASSAGE_MAX_M),
        (0.0, 0.0),
        (FITTING_HULL_RADIUS_M, f32::NAN),
        (FITTING_HULL_RADIUS_M, f32::INFINITY),
        (FITTING_HULL_RADIUS_M, -1.0),
    ];
    for (radius, passage) in bad {
        assert!(!hull_fits_passage(radius, passage), "fits: {radius} {passage}");
        assert_eq!(
            passage_hold_xz(radius, passage, true, inside, Some(outside)),
            Some(outside),
            "held at the last position: {radius} {passage}"
        );
        assert_eq!(passage_hold_xz(radius, passage, true, inside, None), Some(inside));
        assert_eq!(
            passage_hold_xz(radius, passage, false, inside, Some(outside)),
            None,
            "open ground: {radius} {passage}"
        );
    }
    // In the gallery, where a fitting hull meets the walls, a size outside the contract is left
    // unconfined.
    let tunnels = gallery();
    let at = [1.0, -11.0, 2.0];
    let floor_y = tunnels.move_floor(None, at[0], at[2], at[1]).point[1];
    assert!(
        tunnels
            .confine_passage(None, at, floor_y, FITTING_HULL_RADIUS_M, PASSAGE_MAX_M)
            .is_some()
    );
    for (radius, passage) in bad {
        assert_eq!(
            tunnels.confine_passage(None, at, floor_y, radius, passage),
            None,
            "confined: {radius} {passage}"
        );
    }
    // A passage of width 0 is a passage (no hull fits it); the fitting hull fits the fixture's.
    assert_eq!(validate_hull_size(FITTING_HULL_RADIUS_M, 0.0), Ok(()));
    assert!(!hull_fits_passage(FITTING_HULL_RADIUS_M, 0.0));
    assert!(hull_fits_passage(FITTING_HULL_RADIUS_M, PASSAGE_MAX_M));
}

/// The contract stands on the new entry points only: `confine` reads its radius as it does
/// without the passage fit. Its radius clamp reads a zero, negative or NaN radius as the 0.3 m
/// floor.
#[test]
fn confine_keeps_its_radius_clamp() {
    let tunnels = gallery();
    let at = [1.0, -11.0, 2.0];
    let floor_y = tunnels.move_floor(None, at[0], at[2], at[1]).point[1];
    let floored = tunnels.confine(None, at, floor_y, 0.3);
    assert!(floored.is_some());
    for radius in [0.0, -1.0, f32::NEG_INFINITY, f32::NAN] {
        assert!(
            same3(tunnels.confine(None, at, floor_y, radius), floored),
            "{radius}"
        );
    }
}

#[test]
fn validate_hull_size_names_the_first_broken_rule_in_order() {
    use HullSizeErrorKind::{NegativeSize, NotFinite, RadiusNotPositive};
    assert_eq!(validate_hull_size(FITTING_HULL_RADIUS_M, PASSAGE_MAX_M), Ok(()));
    assert_eq!(validate_hull_size(f32::NAN, PASSAGE_MAX_M), Err(NotFinite));
    assert_eq!(validate_hull_size(f32::INFINITY, PASSAGE_MAX_M), Err(NotFinite));
    assert_eq!(
        validate_hull_size(FITTING_HULL_RADIUS_M, f32::NAN),
        Err(NotFinite)
    );
    assert_eq!(validate_hull_size(0.0, PASSAGE_MAX_M), Err(RadiusNotPositive));
    assert_eq!(validate_hull_size(-0.0, PASSAGE_MAX_M), Err(RadiusNotPositive));
    assert_eq!(validate_hull_size(-2.0, PASSAGE_MAX_M), Err(RadiusNotPositive));
    assert_eq!(validate_hull_size(FITTING_HULL_RADIUS_M, -1.0), Err(NegativeSize));
    // Order: not finite, then the radius, then the passage.
    assert_eq!(validate_hull_size(f32::NAN, -1.0), Err(NotFinite));
    assert_eq!(validate_hull_size(0.0, -1.0), Err(RadiusNotPositive));
    let codes: Vec<&str> = HullSizeErrorKind::ALL.iter().map(|k| k.code()).collect();
    assert_eq!(codes, ["not_finite", "radius_not_positive", "negative_size"]);
    for code in codes {
        assert!(
            code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
            "{code} is not a lowercase code"
        );
    }
}

/// The push-out refuses a box or capsule outside the contract, and a push whose arithmetic
/// overflows: the feet come back and nothing is NaN or infinite. Without the contract an
/// infinite radius makes `0 * INFINITY`, and a negative radius pushes an interior point back into
/// the box.
#[test]
fn push_out_of_hull_box_refuses_invalid_inputs_and_never_makes_a_nan() {
    let (center, half, radius) = UNIT_BOX;
    let origin = [0.0, 0.0, 0.0];
    for (feet, center, half, radius) in [
        ([1.25, 0.0], center, half, f32::INFINITY),
        ([0.0, 0.0], origin, [f32::MAX; 2], f32::MAX),
        ([f32::MAX, f32::MAX], [f32::MAX; 3], [f32::MAX; 2], f32::MAX),
        // The stand-off over a measurable hair: the scale leaves the f32 range.
        ([1e-22, 0.25], origin, [0.0, 1.0], 1e20),
    ] {
        let out = push_out_of_hull_box(feet, center, 0.0, half, radius);
        assert!(out.iter().all(|v| v.is_finite()), "{out:?}");
        assert!(
            same(out[0], feet[0]) && same(out[1], feet[1]),
            "refused: {out:?} vs {feet:?}"
        );
    }
    // Finite but absurd: whatever comes back is finite.
    for (feet, half, radius) in [
        ([1.0, 0.0], half, f32::MAX),
        ([1e-30, 0.25], [0.0, 1.0], 1e30),
        ([f32::MIN_POSITIVE, 0.25], [0.0, 1.0], 1e20),
    ] {
        let out = push_out_of_hull_box(feet, center, 0.0, half, radius);
        assert!(out.iter().all(|v| v.is_finite()), "{feet:?} {radius}: {out:?}");
    }
    let inside = [0.5, 0.0];
    for bad in [-radius, 0.0, -0.0, f32::NAN, f32::NEG_INFINITY, f32::INFINITY] {
        assert_eq!(
            push_out_of_hull_box(inside, center, 0.0, half, bad),
            inside,
            "radius {bad}"
        );
    }
    let beside = [1.2, 0.0];
    for bad in [[-1.0, 1.0], [1.0, -1.0], [f32::NAN, 1.0], [1.0, f32::INFINITY]] {
        assert_eq!(
            push_out_of_hull_box(beside, center, 0.0, bad, radius),
            beside,
            "half {bad:?}"
        );
    }
    assert_eq!(
        push_out_of_hull_box(beside, center, f32::NAN, half, radius),
        beside
    );
    assert_eq!(
        push_out_of_hull_box(beside, [0.0, f32::NAN, 0.0], 0.0, half, radius),
        beside
    );
    assert_eq!(
        push_out_of_hull_box(beside, [f32::INFINITY, 0.0, 0.0], 0.0, half, radius),
        beside
    );
    // Non-finite feet: the hull centre's component stands in, then zero.
    let hull = [10.0, 0.0, -4.0];
    assert_eq!(
        push_out_of_hull_box([f32::NAN, 3.0], hull, 0.0, half, radius),
        [10.0, 3.0]
    );
    assert_eq!(
        push_out_of_hull_box([1.0, f32::INFINITY], hull, 0.0, half, radius),
        [1.0, -4.0]
    );
    assert_eq!(
        push_out_of_hull_box([f32::NAN; 2], [f32::NAN; 3], f32::NAN, half, f32::NAN),
        [0.0, 0.0]
    );
    assert_eq!(
        push_out_of_hull_box([f32::NAN, 3.0], hull, 0.0, half, f32::NAN),
        [10.0, 3.0]
    );
}

#[test]
fn validate_hull_box_names_the_first_broken_rule_in_order() {
    use HullSizeErrorKind::{NegativeSize, NotFinite, RadiusNotPositive};
    let (center, half, radius) = UNIT_BOX;
    assert_eq!(validate_hull_box(center, 0.0, half, radius), Ok(()));
    assert_eq!(validate_hull_box(center, 0.0, [0.0, 0.0], radius), Ok(()));
    assert_eq!(validate_hull_box(center, 0.0, [1.0, -0.0], radius), Ok(()));
    assert_eq!(
        validate_hull_box([0.0, f32::NAN, 0.0], 0.0, half, radius),
        Err(NotFinite)
    );
    assert_eq!(
        validate_hull_box(center, f32::INFINITY, half, radius),
        Err(NotFinite)
    );
    assert_eq!(
        validate_hull_box(center, 0.0, [1.0, f32::NAN], radius),
        Err(NotFinite)
    );
    assert_eq!(
        validate_hull_box(center, 0.0, half, f32::NEG_INFINITY),
        Err(NotFinite)
    );
    assert_eq!(validate_hull_box(center, 0.0, half, 0.0), Err(RadiusNotPositive));
    assert_eq!(
        validate_hull_box(center, 0.0, half, -radius),
        Err(RadiusNotPositive)
    );
    assert_eq!(
        validate_hull_box(center, 0.0, [-1.0, 1.0], radius),
        Err(NegativeSize)
    );
    // Order: not finite, then the radius, then the half extents.
    assert_eq!(
        validate_hull_box(center, f32::NAN, [-1.0, 1.0], 0.0),
        Err(NotFinite)
    );
    assert_eq!(
        validate_hull_box(center, 0.0, [-1.0, 1.0], 0.0),
        Err(RadiusNotPositive)
    );
}

/// Every bit pattern of every argument: the push agrees with its reference copy and never
/// returns a NaN or an infinity, through the overflows of huge finite boxes as well.
#[test]
fn push_out_of_hull_box_is_finite_for_every_bit_pattern() {
    let mut rng = Seeded(0x5eed_0007);
    let mut pushed = 0;
    for _ in 0..100_000 {
        let feet = [rng.any_bits(), rng.any_bits()];
        let center = [rng.any_bits(), rng.any_bits(), rng.any_bits()];
        let yaw = rng.any_bits();
        let half = [rng.any_bits(), rng.any_bits()];
        let radius = rng.any_bits();
        let out = push_out_of_hull_box(feet, center, yaw, half, radius);
        assert!(
            out.iter().all(|v| v.is_finite()),
            "{feet:?} {center:?} {yaw} {half:?} {radius} -> {out:?}"
        );
        let reference = reference_push_out_of_hull_box(feet, center, yaw, half, radius);
        assert!(
            same(out[0], reference[0]) && same(out[1], reference[1]),
            "{feet:?} {center:?} {yaw} {half:?} {radius}: {out:?} vs {reference:?}"
        );
        if !(out[0].to_bits() == feet[0].to_bits() && out[1].to_bits() == feet[1].to_bits()) {
            pushed += 1;
        }
    }
    assert!(pushed > 100, "some valid boxes are among the patterns ({pushed})");
}

// --- The old routes run their own code -------------------------------------------------------------

fn compat_source(file: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/compat")
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The lines inside a function, ending at the closing brace with its signature's indentation.
fn function_body<'a>(source: &'a str, signature: &str) -> Vec<&'a str> {
    let lines: Vec<&str> = source.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.trim_start().starts_with(signature))
        .unwrap_or_else(|| panic!("no `{signature}`"));
    let open = (start..lines.len()).find(|&i| lines[i].ends_with('{')).unwrap();
    let indent = &lines[start][..lines[start].len() - lines[start].trim_start().len()];
    let close = (open + 1..lines.len())
        .find(|&i| lines[i].strip_prefix(indent) == Some("}"))
        .unwrap();
    lines[open + 1..close].to_vec()
}

/// A method body ends at its own indentation, before the next method or the enclosing impl.
#[test]
fn function_body_stops_at_the_methods_closing_brace() {
    let source = "impl Example {\n    pub fn first(\n        &self,\n    ) {\n        if true {\n            work();\n        }\n    }\n\n    pub fn second(&self) {\n        other();\n    }\n}\n";
    assert_eq!(
        function_body(source, "pub fn first("),
        ["        if true {", "            work();", "        }"]
    );
    assert_eq!(function_body(source, "pub fn second("), ["        other();"]);
    assert_eq!(
        function_body("pub fn free() {\n    work();\n}\n", "pub fn free("),
        ["    work();"]
    );
}

/// `confine` and `ground_hover_hull` are the routes every existing caller takes, and neither
/// reads the new rules. `confine` is the body it has without the passage fit; `confine_passage`
/// is one fit test in front of that call. The ground step is the body it has without the hold, and
/// the held step is that body with the hold block and nothing else inserted. So the old routes meet no
/// `Option` of the new rules and no new arithmetic, and the two ground steps cannot drift apart.
/// Pinned on the source text; the bits are pinned by `tests/mesh_bits.rs` and by the seeded
/// comparisons above.
#[test]
fn the_old_routes_run_their_own_code() {
    let state = compat_source("state.rs");
    let hover = compat_source("hover_ground.rs");

    let confine = function_body(&state, "pub fn confine(").join("\n");
    for token in [
        "passage",
        "Passage",
        "_inner",
        "hull_fits_passage",
        "validate_hull_size",
    ] {
        assert!(!confine.contains(token), "`confine` reads `{token}`:\n{confine}");
    }
    assert!(
        confine.contains("let radius = det_clamp(radius, 0.3, 6.0);"),
        "`confine` still clamps the disc itself:\n{confine}"
    );
    assert_eq!(
        function_body(&state, "pub fn confine_passage(").join("\n"),
        "        if !hull_fits_passage(radius, passage_max_m) {\n            \
         return None;\n        }\n        self.confine(terrain, pos, floor_y, radius)"
    );

    let step = function_body(&hover, "pub fn ground_hover_hull<N>(").join("\n");
    let held = function_body(&hover, "pub fn ground_hover_hull_held<N>(");
    for token in ["hold", "Hold", "held", "Held", "passage", "Passage"] {
        assert!(
            !step.contains(token),
            "`ground_hover_hull` reads `{token}`:\n{step}"
        );
    }
    let h0 = held
        .iter()
        .position(|l| l.starts_with("    // The passage-mouth hold"))
        .expect("the hold block");
    let h1 = (h0..held.len())
        .find(|&i| held[i] == "    }")
        .expect("the hold block's end");
    // After the wall rule, before the ledge rule.
    assert_eq!(held[h0 - 1], "    }");
    assert!(held[h0 - 2..h0 - 1].iter().any(|l| l.contains("stop_horizontal")));
    assert!(held[h1 + 1].starts_with("    if (floor_y - prev_floor).abs() > LEDGE_M {"));
    let without: Vec<&str> = held[..h0]
        .iter()
        .copied()
        .chain(held[h1 + 1..].iter().copied())
        .collect();
    assert_eq!(
        without.join("\n"),
        step,
        "the held step is the old step plus the hold block"
    );
}

/// The files the compat rules moved into carry no copy header: the engine's licence line is their
/// first line, nothing about a source follows it, and no baked-file format id is spelled in them.
#[test]
fn the_moved_compat_files_carry_no_copy_header_and_no_file_format() {
    for file in ["state.rs", "hover_ground.rs", "onfoot/mod.rs"] {
        let text = compat_source(file);
        assert_eq!(
            text.lines().next(),
            Some("// SPDX-License-Identifier: MPL-2.0"),
            "{file}"
        );
        assert!(
            !text.contains("// Portions"),
            "{file} still carries a copy header"
        );
        assert!(!text.contains("tunnels/"), "{file} spells a baked-file format id");
    }
}

/// A hull that fits takes the unheld step, bit for bit, hold or no hold. The two ground steps are
/// separate functions, so this compares their code on the same seeds, not a wrapper with its
/// callee.
#[test]
fn a_hull_that_fits_takes_the_unheld_step_bit_for_bit() {
    let tunnels = gallery();
    let off = TunnelsState::<()>::disabled();
    let mut rng = Seeded(0x5eed_0008);
    let mut confined = 0;
    for i in 0..50_000 {
        let state = if i % 10 == 0 { &off } else { &tunnels };
        let inside = rng.chance(50);
        let ground = if inside { -12.0 } else { 0.0 };
        let altitude = rng.range(0.0, 3.0);
        let pos = [rng.range(-25.0, 25.0), ground + altitude, rng.range(-25.0, 25.0)];
        let last = rng.chance(85).then(|| {
            let y = if rng.chance(50) { -12.0 } else { 0.0 } + rng.range(0.0, 3.0);
            [rng.range(-25.0, 25.0), y, rng.range(-25.0, 25.0)]
        });
        let radius = rng.range(0.01, 10.9);
        let hold = PassageHold {
            radius_m: radius,
            passage_max_m: PASSAGE_MAX_M,
        };
        assert!(hull_fits_passage(hold.radius_m, hold.passage_max_m));
        let mut a = Hull::new(pos, altitude);
        a.on_foot = rng.chance(10);
        a.yaw = rng.range(-3.2, 3.2);
        a.velocity = [rng.range(-9.0, 9.0), rng.range(-3.0, 3.0), rng.range(-9.0, 9.0)];
        a.vertical_vel = rng.range(-4.0, 4.0);
        let mut b = a;
        let fa = ground_hover_hull(&mut a, last, None, state, &NoGroundDelta, &TILT);
        let fb = ground_hover_hull_held(&mut b, last, None, state, &NoGroundDelta, &TILT, Some(hold));
        assert_eq!(fa.to_bits(), fb.to_bits(), "floor: {pos:?} {last:?}");
        assert!(a.same_bits(&b), "{a:?} vs {b:?}");
        let fits = state.confine_passage(None, pos, ground, radius, PASSAGE_MAX_M);
        if fits.is_some() {
            confined += 1;
        }
        assert!(
            same3(fits, state.confine(None, pos, ground, radius)),
            "{pos:?} {radius}"
        );
    }
    assert!(confined > 1_000, "the seeds reach the gallery walls ({confined})");
}
