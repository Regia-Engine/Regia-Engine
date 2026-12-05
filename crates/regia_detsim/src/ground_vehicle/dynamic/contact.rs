// SPDX-License-Identifier: MPL-2.0
//! Vehicle-vehicle and vehicle-obstacle contact for [`super::step`] vehicles (ADR-10567).
//!
//! Each vehicle is an oriented box in XZ (`half_length_m` along the nose, `half_width_m` across)
//! with a vertical extent of `body_height_m` centered on its center of mass. A [`StaticBox`] is an
//! obstacle box that never moves (zero inverse mass): walls, buildings, rocks. Two boxes whose
//! vertical extents do not overlap never touch (a bridge over a road).
//!
//! [`step_fleet`] steps every vehicle with [`super::step`], then runs
//! [`FleetContactConfig::iterations`] contact passes. One pass visits the vehicle pairs `(i, j)`,
//! `i < j`, in slice order, then every vehicle against every obstacle, in slice order. Each pair
//! sees the corrections of the pairs before it (the order rule of the lockstep contact solver,
//! ADR-8563).
//!
//! # One contact
//!
//! 1. **Separating axes** (Gottschalk, Lin and Manocha, "OBBTree", SIGGRAPH 1996; C. Ericson,
//!    *Real-Time Collision Detection*, 2005, § 4.4): the four box axes (A's nose and right, then
//!    B's). A pair overlaps when every axis's projected intervals overlap. The axis with the
//!    smallest overlap is the contact normal, pointing from A to B; on a tie the earlier axis
//!    wins, and the box that owns the axis is the reference.
//! 2. **Contact point:** the other (incident) box's vertex deepest along the normal, or the
//!    midpoint of its two deepest vertices when they lie within [`EDGE_TOLERANCE_M`] of each other
//!    (an edge lying flat on a face).
//! 3. **Impulse** (the sequential-impulse response: D. Baraff, *Physically Based Modeling*, SIGGRAPH
//!    1997 course notes; E. Catto, "Iterative Dynamics with Temporal Coherence", GDC 2005): with the
//!    relative velocity `vn` along the normal at the contact point, a closing pair (`vn < 0`) takes
//!    `j = −(1 + e) vn / K`, with `K = 1/ma + 1/mb + (ra × n)² / Ia + (rb × n)² / Ib` over the yaw
//!    inertias, and the restitution `e` from the [`FleetContactConfig`]. A tangential impulse
//!    follows, capped by Coulomb friction (`|jt| <= μ j`, `μ` from the configuration).
//! 4. **Push:** the overlap past [`SLOP_M`] times `push_fraction`, split by inverse mass.
//!
//! Only the horizontal velocity, the yaw rate and the XZ position change; the suspension answers
//! the new position on the next step. A pair that closes faster than one box length per tick can
//! pass through each other (no swept test): at 60 Hz that is about 260 m/s for the default car.
//! The cost is `O(n²)` pairs with a bounding-circle reject; the module is meant for tens of
//! vehicles, not thousands.

use core::fmt;

use crate::float::det_max;
use crate::hover::host::FloorSampler;
use crate::math;

use super::super::wheeled::WheeledInput;
use super::super::{FieldRange, GroundParamsError, GroundParamsErrorKind, GroundReport, WorldPhysics};
use super::{DynamicParams, DynamicState};

/// Overlap left unresolved so resting contacts do not jitter, meters.
pub const SLOP_M: f32 = 0.005;
/// Two support vertices within this distance along the normal form an edge contact (their
/// midpoint is the contact point), meters.
pub const EDGE_TOLERANCE_M: f32 = 0.001;

/// An obstacle box that never moves.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct StaticBox {
    /// Center `[x, z]`, meters.
    pub center: [f32; 2],
    /// Heading about +Y, radians (the box's length runs along `(-sin(yaw), -cos(yaw))`).
    pub yaw: f32,
    /// Half the length, meters. Valid: above 0, at most 1e4.
    pub half_length_m: f32,
    /// Half the width, meters. Valid: above 0, at most 1e4.
    pub half_width_m: f32,
    /// Bottom of the box, meters.
    pub y_min: f32,
    /// Top of the box, meters. Valid: above `y_min`.
    pub y_max: f32,
}

impl StaticBox {
    /// `Ok` when every field is finite and valid.
    pub fn validate(&self) -> Result<(), GroundParamsError> {
        for (name, value) in [
            ("obstacle.center_x", self.center[0]),
            ("obstacle.center_z", self.center[1]),
            ("obstacle.yaw", self.yaw),
            ("obstacle.y_min", self.y_min),
            ("obstacle.y_max", self.y_max),
        ] {
            if !value.is_finite() {
                return Err(GroundParamsError {
                    field: name,
                    kind: GroundParamsErrorKind::NotFinite,
                    value,
                });
            }
        }
        FieldRange::open("obstacle.half_length_m", 0.0, 1.0e4).check(self.half_length_m)?;
        FieldRange::open("obstacle.half_width_m", 0.0, 1.0e4).check(self.half_width_m)?;
        if self.y_max <= self.y_min {
            return Err(GroundParamsError {
                field: "obstacle.y_max",
                kind: GroundParamsErrorKind::OutOfRange,
                value: self.y_max,
            });
        }
        Ok(())
    }
}

/// The contact settings of a fleet.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FleetContactConfig {
    /// Contact passes per step. Valid: 1 to 8.
    pub iterations: u32,
    /// Restitution of every contact (vehicle pairs and obstacles). Valid: 0 to 1.
    pub restitution: f32,
    /// Coulomb friction coefficient of every contact. Valid: 0 to 3.
    pub friction: f32,
    /// The share of the overlap (past [`SLOP_M`]) pushed out per pass. Valid: above 0, at most 1.
    pub push_fraction: f32,
}

impl FleetContactConfig {
    /// Two passes, restitution 0.2, friction 0.5, push 0.8.
    pub const DEFAULT: FleetContactConfig = FleetContactConfig {
        iterations: 2,
        restitution: 0.2,
        friction: 0.5,
        push_fraction: 0.8,
    };

    /// `Ok` when every field is finite and valid.
    pub fn validate(&self) -> Result<(), GroundParamsError> {
        if self.iterations == 0 || self.iterations > 8 {
            return Err(GroundParamsError {
                field: "contact.iterations",
                kind: GroundParamsErrorKind::OutOfRange,
                value: self.iterations as f32,
            });
        }
        FieldRange::closed("contact.restitution", 0.0, 1.0).check(self.restitution)?;
        FieldRange::closed("contact.friction", 0.0, 3.0).check(self.friction)?;
        FieldRange::open("contact.push_fraction", 0.0, 1.0).check(self.push_fraction)?;
        Ok(())
    }
}

impl Default for FleetContactConfig {
    fn default() -> Self {
        FleetContactConfig::DEFAULT
    }
}

/// The fixed part of a fleet: each vehicle's parameters (parallel to the states), the obstacles
/// and the contact settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FleetSetup<'a> {
    /// Parameters per vehicle slot, parallel to the states and inputs.
    pub params: &'a [DynamicParams],
    /// The static obstacles; one that fails [`StaticBox::validate`] is skipped.
    pub obstacles: &'a [StaticBox],
    /// The contact settings.
    pub config: FleetContactConfig,
}

/// What a vehicle touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum VehicleContactOther {
    /// Another vehicle, by slot.
    Vehicle(u32),
    /// A static obstacle, by slot.
    Obstacle(u32),
}

/// One resolved contact (for the game's damage and sound rules).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct VehicleContact {
    /// The pass that found it (0-based).
    pub pass: u32,
    /// The vehicle slot (the lower one of a vehicle pair).
    pub vehicle: u32,
    /// The other body.
    pub other: VehicleContactOther,
    /// Overlap before the push, meters.
    pub depth: f32,
    /// Contact normal `[x, z]` from `vehicle` to `other`.
    pub normal: [f32; 2],
    /// Contact point `[x, z]`.
    pub point: [f32; 2],
    /// Normal impulse, N·s (0 for a separating pair that only overlapped).
    pub impulse: f32,
    /// Closing speed along the normal before the impulse, m/s (0 when separating).
    pub closing_m_s: f32,
}

/// What a fleet step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FleetStats {
    /// Vehicles whose step recovered from a non-finite state.
    pub recovered: u32,
    /// Contacts resolved over every pass.
    pub contacts: u32,
}

/// Why [`step_fleet`] refused a call. [`FleetError::code`] is the protocol code.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FleetError {
    /// The parameter, input and state slices differ in length (`length_mismatch`).
    LengthMismatch {
        /// Vehicle states.
        states: usize,
        /// Parameter sets.
        params: usize,
        /// Inputs.
        inputs: usize,
    },
    /// The contact configuration is invalid (`bad_config`).
    BadConfig(GroundParamsError),
}

impl FleetError {
    /// The error code: lowercase ascii.
    pub const fn code(&self) -> &'static str {
        match self {
            FleetError::LengthMismatch { .. } => "length_mismatch",
            FleetError::BadConfig(_) => "bad_config",
        }
    }
}

impl fmt::Display for FleetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FleetError::LengthMismatch {
                states,
                params,
                inputs,
            } => write!(
                f,
                "length_mismatch: {states} states, {params} parameter sets, {inputs} inputs"
            ),
            FleetError::BadConfig(e) => write!(f, "bad_config: {e}"),
        }
    }
}

impl std::error::Error for FleetError {}

/// A box in XZ for the separating-axis test (shared with the hover hulls' contact pass,
/// `hover::host`, ADR-10747).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Obb {
    center: [f32; 2],
    /// Unit nose and right axes.
    axes: [[f32; 2]; 2],
    /// Half extents along the axes.
    half: [f32; 2],
    y_min: f32,
    y_max: f32,
}

impl Obb {
    pub(crate) fn new(center: [f32; 2], yaw: f32, half_length: f32, half_width: f32, y: [f32; 2]) -> Self {
        let (s, c) = (math::sin(yaw), math::cos(yaw));
        Obb {
            center,
            axes: [[-s, -c], [c, -s]],
            half: [half_length, half_width],
            y_min: y[0],
            y_max: y[1],
        }
    }

    fn of_vehicle(params: &DynamicParams, state: &DynamicState) -> Self {
        let half_h = 0.5 * params.body_height_m;
        Obb::new(
            [state.pos[0], state.pos[2]],
            state.yaw,
            params.half_length_m,
            params.half_width_m,
            [state.pos[1] - half_h, state.pos[1] + half_h],
        )
    }

    pub(crate) fn of_static(b: &StaticBox) -> Self {
        Obb::new(
            b.center,
            b.yaw,
            b.half_length_m,
            b.half_width_m,
            [b.y_min, b.y_max],
        )
    }

    fn radius_along(&self, axis: [f32; 2]) -> f32 {
        self.half[0] * dot(self.axes[0], axis).abs() + self.half[1] * dot(self.axes[1], axis).abs()
    }

    fn bound(&self) -> f32 {
        math::sqrt(self.half[0] * self.half[0] + self.half[1] * self.half[1])
    }

    /// Corners in a fixed order: (+nose, +right), (+nose, −right), (−nose, −right), (−nose, +right).
    fn corners(&self) -> [[f32; 2]; 4] {
        let [f, r] = self.axes;
        let (a, b) = (self.half[0], self.half[1]);
        let at = |sa: f32, sb: f32| {
            [
                self.center[0] + f[0] * (sa * a) + r[0] * (sb * b),
                self.center[1] + f[1] * (sa * a) + r[1] * (sb * b),
            ]
        };
        [at(1.0, 1.0), at(1.0, -1.0), at(-1.0, -1.0), at(-1.0, 1.0)]
    }
}

#[inline]
fn dot(a: [f32; 2], b: [f32; 2]) -> f32 {
    a[0] * b[0] + a[1] * b[1]
}

/// The overlap of two boxes: the normal from `a` to `b`, the depth and the contact point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Manifold {
    pub(crate) normal: [f32; 2],
    pub(crate) depth: f32,
    pub(crate) point: [f32; 2],
}

/// The separating-axis test (see the module docs); `None` when the boxes do not overlap.
pub(crate) fn overlap(a: &Obb, b: &Obb) -> Option<Manifold> {
    if a.y_max <= b.y_min || b.y_max <= a.y_min {
        return None;
    }
    let d = [b.center[0] - a.center[0], b.center[1] - a.center[1]];
    let reach = a.bound() + b.bound();
    if dot(d, d) >= reach * reach {
        return None;
    }
    let axes = [a.axes[0], a.axes[1], b.axes[0], b.axes[1]];
    let mut best: Option<(usize, f32, [f32; 2])> = None;
    for (k, axis) in axes.into_iter().enumerate() {
        let dist = dot(d, axis);
        let depth = a.radius_along(axis) + b.radius_along(axis) - dist.abs();
        if depth.is_nan() || depth <= 0.0 {
            return None;
        }
        if best.is_none_or(|(_, best_depth, _)| depth < best_depth) {
            let normal = if dist < 0.0 { [-axis[0], -axis[1]] } else { axis };
            best = Some((k, depth, normal));
        }
    }
    let (k, depth, normal) = best?;
    // The incident box's deepest vertices: B's lowest along n when A owns the axis, A's highest
    // along n (B's lowest along −n) otherwise.
    let (incident, dir) = if k < 2 {
        (b.corners(), normal)
    } else {
        (a.corners(), [-normal[0], -normal[1]])
    };
    let mut first = (f32::INFINITY, [0.0, 0.0]);
    let mut second = (f32::INFINITY, [0.0, 0.0]);
    for c in incident {
        let p = dot(c, dir);
        if p < first.0 {
            second = first;
            first = (p, c);
        } else if p < second.0 {
            second = (p, c);
        }
    }
    let point = if second.0 - first.0 <= EDGE_TOLERANCE_M {
        [0.5 * (first.1[0] + second.1[0]), 0.5 * (first.1[1] + second.1[1])]
    } else {
        first.1
    };
    Some(Manifold { normal, depth, point })
}

/// One body's mutable part and mass terms in a contact.
struct Side<'a> {
    state: Option<&'a mut DynamicState>,
    center: [f32; 2],
    inv_mass: f32,
    inv_inertia: f32,
}

impl Side<'_> {
    fn velocity_at(&self, r: [f32; 2]) -> [f32; 2] {
        match &self.state {
            Some(s) => [s.vel[0] + s.yaw_rate * r[1], s.vel[2] - s.yaw_rate * r[0]],
            None => [0.0, 0.0],
        }
    }

    /// Apply the impulse `j·dir` at the offset `r`.
    fn apply(&mut self, dir: [f32; 2], j: f32, r: [f32; 2]) {
        let (inv_mass, inv_inertia) = (self.inv_mass, self.inv_inertia);
        if let Some(s) = self.state.as_deref_mut() {
            s.vel[0] += inv_mass * j * dir[0];
            s.vel[2] += inv_mass * j * dir[1];
            s.yaw_rate += inv_inertia * j * cross(r, dir);
        }
    }

    fn push(&mut self, dir: [f32; 2], distance: f32) {
        if let Some(s) = self.state.as_deref_mut() {
            s.pos[0] += dir[0] * distance;
            s.pos[2] += dir[1] * distance;
        }
    }
}

/// The yaw torque of a unit force `n` at the offset `r` (this module's yaw convention):
/// `r.z n.x − r.x n.z`.
#[inline]
fn cross(r: [f32; 2], n: [f32; 2]) -> f32 {
    r[1] * n[0] - r[0] * n[1]
}

/// Resolve one manifold between `a` and `b`; returns `(impulse, closing speed)`.
fn resolve(a: &mut Side<'_>, b: &mut Side<'_>, m: &Manifold, config: &FleetContactConfig) -> (f32, f32) {
    let FleetContactConfig {
        restitution,
        friction,
        push_fraction,
        ..
    } = *config;
    let n = m.normal;
    let ra = [m.point[0] - a.center[0], m.point[1] - a.center[1]];
    let rb = [m.point[0] - b.center[0], m.point[1] - b.center[1]];
    let va = a.velocity_at(ra);
    let vb = b.velocity_at(rb);
    let rel = [vb[0] - va[0], vb[1] - va[1]];
    let vn = dot(rel, n);
    let ca = cross(ra, n);
    let cb = cross(rb, n);
    let k = a.inv_mass + b.inv_mass + ca * ca * a.inv_inertia + cb * cb * b.inv_inertia;
    let mut impulse = 0.0;
    let mut closing = 0.0;
    if vn < 0.0 && k > 0.0 {
        closing = -vn;
        impulse = -(1.0 + restitution) * vn / k;
        a.apply(n, -impulse, ra);
        b.apply(n, impulse, rb);
        // Coulomb friction along the sliding direction after the normal impulse.
        let va = a.velocity_at(ra);
        let vb = b.velocity_at(rb);
        let rel = [vb[0] - va[0], vb[1] - va[1]];
        let vn2 = dot(rel, n);
        let tangent = [rel[0] - vn2 * n[0], rel[1] - vn2 * n[1]];
        let speed = math::sqrt(dot(tangent, tangent));
        if speed > 1.0e-6 {
            let t = [tangent[0] / speed, tangent[1] / speed];
            let ta = cross(ra, t);
            let tb = cross(rb, t);
            let kt = a.inv_mass + b.inv_mass + ta * ta * a.inv_inertia + tb * tb * b.inv_inertia;
            if kt > 0.0 {
                let cap = friction * impulse;
                let jt = crate::float::det_min(speed / kt, cap);
                // `jt` opposes the sliding of B relative to A.
                a.apply(t, jt, ra);
                b.apply(t, -jt, rb);
            }
        }
    }
    let lin = a.inv_mass + b.inv_mass;
    if lin > 0.0 {
        let push = det_max(m.depth - SLOP_M, 0.0) * push_fraction;
        let share_a = a.inv_mass / lin;
        let share_b = b.inv_mass / lin;
        a.push(n, -(push * share_a));
        b.push(n, push * share_b);
    }
    (impulse, closing)
}

fn side_of<'a>(params: &DynamicParams, state: &'a mut DynamicState) -> Side<'a> {
    Side {
        center: [state.pos[0], state.pos[2]],
        inv_mass: 1.0 / params.mass_kg,
        inv_inertia: 1.0 / params.yaw_inertia_kg_m2,
        state: Some(state),
    }
}

/// Step every vehicle with [`super::step`], then resolve their contacts with each other and with
/// the setup's obstacles ([`resolve_contacts`]; see the module docs). The setup's `params`, the
/// `states` and the `inputs` are parallel slices; the contacts found are written to `contacts`
/// (cleared first; reserve its capacity to keep the step free of allocation). Parameters are not
/// validated here (call `validate` when they are loaded); the contact configuration is. A `dt`
/// that is not finite and above 0 changes nothing.
pub fn step_fleet<S: FloorSampler + ?Sized>(
    setup: &FleetSetup<'_>,
    world: &WorldPhysics,
    floor: &S,
    states: &mut [DynamicState],
    inputs: &[WheeledInput],
    dt: f32,
    contacts: &mut Vec<VehicleContact>,
) -> Result<FleetStats, FleetError> {
    // About 3 µs per vehicle plus the O(n²) contact pass: a fleet of tens passes 0.1 ms a tick.
    let _span = tracing::trace_span!("detsim_ground_vehicle_fleet", vehicles = states.len()).entered();
    contacts.clear();
    if setup.params.len() != states.len() || inputs.len() != states.len() {
        return Err(FleetError::LengthMismatch {
            states: states.len(),
            params: setup.params.len(),
            inputs: inputs.len(),
        });
    }
    setup.config.validate().map_err(FleetError::BadConfig)?;
    let mut stats = FleetStats::default();
    if !(dt.is_finite() && dt > 0.0) {
        return Ok(stats);
    }
    for ((p, s), input) in setup.params.iter().zip(states.iter_mut()).zip(inputs) {
        let report: GroundReport = super::step(p, world, floor, s, input, dt);
        stats.recovered += u32::from(report.recovered);
    }
    stats.contacts = resolve_contacts(setup, states, contacts)?;
    Ok(stats)
}

/// The contact passes of [`step_fleet`] alone, for a host that steps its vehicles itself: the
/// setup's `iterations` passes over the vehicle pairs, then the obstacles. Appends to `contacts`
/// (not cleared) and returns how many it appended.
pub fn resolve_contacts(
    setup: &FleetSetup<'_>,
    states: &mut [DynamicState],
    contacts: &mut Vec<VehicleContact>,
) -> Result<u32, FleetError> {
    let FleetSetup {
        params,
        obstacles,
        config,
    } = *setup;
    if params.len() != states.len() {
        return Err(FleetError::LengthMismatch {
            states: states.len(),
            params: params.len(),
            inputs: states.len(),
        });
    }
    config.validate().map_err(FleetError::BadConfig)?;
    let mut count = 0_u32;
    for pass in 0..config.iterations {
        for (i, pa) in params.iter().enumerate() {
            for (j, pb) in params.iter().enumerate().skip(i + 1) {
                let (lo, hi) = states.split_at_mut(j);
                let (sa, sb) = (&mut lo[i], &mut hi[0]);
                let Some(m) = overlap(&Obb::of_vehicle(pa, sa), &Obb::of_vehicle(pb, sb)) else {
                    continue;
                };
                let mut a = side_of(pa, sa);
                let mut b = side_of(pb, sb);
                let (impulse, closing) = resolve(&mut a, &mut b, &m, &config);
                count += 1;
                contacts.push(VehicleContact {
                    pass,
                    vehicle: i as u32,
                    other: VehicleContactOther::Vehicle(j as u32),
                    depth: m.depth,
                    normal: m.normal,
                    point: m.point,
                    impulse,
                    closing_m_s: closing,
                });
            }
        }
        for (i, (p, s)) in params.iter().zip(states.iter_mut()).enumerate() {
            for (o, obstacle) in obstacles.iter().enumerate() {
                if obstacle.validate().is_err() {
                    continue;
                }
                let Some(m) = overlap(&Obb::of_vehicle(p, s), &Obb::of_static(obstacle)) else {
                    continue;
                };
                let mut a = side_of(p, s);
                let mut b = Side {
                    state: None,
                    center: obstacle.center,
                    inv_mass: 0.0,
                    inv_inertia: 0.0,
                };
                let (impulse, closing) = resolve(&mut a, &mut b, &m, &config);
                count += 1;
                contacts.push(VehicleContact {
                    pass,
                    vehicle: i as u32,
                    other: VehicleContactOther::Obstacle(o as u32),
                    depth: m.depth,
                    normal: m.normal,
                    point: m.point,
                    impulse,
                    closing_m_s: closing,
                });
            }
        }
    }
    Ok(count)
}

/// The overlap depth of two vehicles' boxes, meters (0 when they do not touch): for tests and
/// debug views.
pub fn vehicle_overlap(pa: &DynamicParams, a: &DynamicState, pb: &DynamicParams, b: &DynamicState) -> f32 {
    overlap(&Obb::of_vehicle(pa, a), &Obb::of_vehicle(pb, b)).map_or(0.0, |m| m.depth)
}

/// The overlap depth of a vehicle's box and an obstacle, meters (0 when they do not touch).
pub fn obstacle_overlap(p: &DynamicParams, s: &DynamicState, obstacle: &StaticBox) -> f32 {
    overlap(&Obb::of_vehicle(p, s), &Obb::of_static(obstacle)).map_or(0.0, |m| m.depth)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obb(x: f32, z: f32, yaw: f32) -> Obb {
        Obb::new([x, z], yaw, 2.0, 1.0, [0.0, 1.0])
    }

    #[test]
    fn separated_boxes_do_not_overlap_and_overlapping_ones_give_the_shallow_axis() {
        assert!(overlap(&obb(0.0, 0.0, 0.0), &obb(0.0, -4.5, 0.0)).is_none());
        // Nose to tail along -Z, 0.5 m deep: the normal is A's nose axis (0, -1).
        let m = overlap(&obb(0.0, 0.0, 0.0), &obb(0.0, -3.5, 0.0)).expect("overlap");
        assert_eq!(m.normal, [0.0, -1.0]);
        assert!((m.depth - 0.5).abs() < 1e-6);
        // Side by side, 0.25 m deep: the normal is A's right axis (+X).
        let m = overlap(&obb(0.0, 0.0, 0.0), &obb(1.75, 0.0, 0.0)).expect("overlap");
        assert_eq!(m.normal, [1.0, 0.0]);
        assert!((m.depth - 0.25).abs() < 1e-6);
        // Different heights never touch.
        let high = Obb::new([0.0, -3.5], 0.0, 2.0, 1.0, [1.5, 2.5]);
        assert!(overlap(&obb(0.0, 0.0, 0.0), &high).is_none());
    }

    #[test]
    fn a_corner_hit_has_its_point_at_the_corner() {
        // B rotated 45° with a corner poking into A's right face.
        let b = obb(
            1.0 + 3.0 * core::f32::consts::FRAC_1_SQRT_2 - 0.1,
            0.0,
            core::f32::consts::FRAC_PI_4,
        );
        let a = obb(0.0, 0.0, 0.0);
        let m = overlap(&a, &b).expect("overlap");
        assert!(m.normal[1].abs() < 1e-6, "{m:?}");
        assert!(m.normal[0] > 0.0);
        assert!((m.depth - 0.1).abs() < 1e-4, "{m:?}");
        assert!(m.point[0] > 0.85 && m.point[0] < 0.95, "{m:?}");
    }

    #[test]
    fn bad_config_and_mismatched_slices_have_codes() {
        let mut out = Vec::new();
        let mut states = [DynamicState::default()];
        let setup = FleetSetup {
            params: &[],
            obstacles: &[],
            config: FleetContactConfig::DEFAULT,
        };
        let err = step_fleet(
            &setup,
            &WorldPhysics::EARTH,
            &crate::hover::host::FlatFloor(0.0),
            &mut states,
            &[],
            1.0 / 60.0,
            &mut out,
        )
        .expect_err("mismatch");
        assert_eq!(err.code(), "length_mismatch");
        let bad = FleetContactConfig {
            iterations: 0,
            ..FleetContactConfig::DEFAULT
        };
        let setup = FleetSetup {
            params: &[DynamicParams::DEFAULT],
            obstacles: &[],
            config: bad,
        };
        let err = step_fleet(
            &setup,
            &WorldPhysics::EARTH,
            &crate::hover::host::FlatFloor(0.0),
            &mut states,
            &[WheeledInput::default()],
            1.0 / 60.0,
            &mut out,
        )
        .expect_err("config");
        assert_eq!(err.code(), "bad_config");
    }
}
